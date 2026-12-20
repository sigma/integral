//! High-level device state machine for the INTEGRA-7.
//!
//! [`DeviceState`] owns the mixer state, send queue, and echo suppression.
//! It is platform-agnostic: the caller feeds it incoming MIDI bytes and a
//! monotonic timestamp, and it returns outbound messages + state changes.
//!
//! # Usage pattern (from a web or VST host)
//!
//! ```text
//! loop {
//!     // 1. Feed incoming DT1s
//!     if let Ok(dt1) = sysex::parse_dt1(&raw_bytes) {
//!         let changed = device.handle_dt1(&dt1.address, &dt1.data, now_ms);
//!     }
//!     // 2. Drain outbound queue
//!     while let Some(msg) = device.drain(now_ms) {
//!         midi_output.send(&msg);
//!     }
//!     // 3. Read state for rendering
//!     let state = device.state();
//! }
//! ```

use std::collections::{HashMap, VecDeque};
use std::ops::Range;

use crate::address::{Address, DataSize};
use crate::block_field::{BlockField, FieldIndexError};
use crate::device_spec::{INTEGRA7, KeyOutOfRange};
use thiserror::Error;

use crate::expansion_load::{self, LoadAction, LoadMachine, LoadOutcome, LoadPlan};
use crate::expansion_slots::{self, ExpansionSlots};
use crate::expansions::Expansion;
use crate::midi_bridge::RequestTracker;
use crate::mixer_load::{self, MixerBlock};
use crate::param_registry::{
    CompEqKit, MixerField, MixerFieldError, MixerScope, MixerScopeKind, mixer_field_address,
};
use crate::params::{self, ToneType, part};
use crate::parse_helpers::encode_ascii_name;
use crate::part_settings::{self, PartSetting, PartSettingError};
use crate::pcm_synth::{PcmsCommonField, PcmsPartialField, PcmsPmtField};
use crate::read_tracker::SentReads;
use crate::sn_acoustic::SnaCommonField;
use crate::sn_drum::{SndCommonField, SndNoteField};
use crate::sn_synth::{SnSynthTone, SnSynthToneBlocks, SnsBlock, SnsCommonField, SnsPartialField};
use crate::state::{EqState, FxState, MixerState, SurroundPartState};
use crate::studio_set_settings::{StudioSetField, StudioSetFieldError};
use crate::sysex;
use crate::system::{self, SystemField, SystemValueOutOfRange};

/// Minimum interval between SysEx sends (ms).
///
/// Twice the "approximately 20 ms" of the MIDI Implementation, on measurement:
/// over an RTP-MIDI link the device answered 147 of 200 back-to-back
/// Part-block RQ1s at a 20 ms gap and all 200 at 40 ms, dropping the rest
/// without an error ([#446]). The queue carries RQ1s as well as DT1s, so it
/// paces for the reads. Whether every DT1 lands below 40 ms is untested.
///
/// [#446]: https://github.com/sigma/integral/issues/446#issuecomment-6706325991
pub const THROTTLE_MS: f64 = 40.0;

/// Duration to suppress incoming DT1 echoes after a local send (ms).
const ECHO_SUPPRESS_MS: f64 = 150.0;

/// How long a tracked read (SN Synth or mixer block) waits for its reply
/// before it is sent again (ms).
const REPLY_TIMEOUT_MS: f64 = 2000.0;

/// How many times an unanswered tracked read is sent again.
pub(crate) const MAX_RETRIES: u8 = 2;

// ---------------------------------------------------------------------------
// Send queue
// ---------------------------------------------------------------------------

/// Whole 4-byte groups that fit in one DT1.
const CHUNK: usize = sysex::MAX_DT1_DATA / 4 * 4;

struct QueuedMessage {
    key: String,
    bytes: Vec<u8>,
    /// Whether `key` is a request whose reply the request tracker awaits
    /// once the message is sent.
    tracked: bool,
    /// The device addresses a DT1 writes (`None` for other messages).
    span: Option<Range<u32>>,
}

impl QueuedMessage {
    /// Whether it is a read (an RQ1, this state's own or a caller's), which
    /// a new write may overtake.
    fn is_read(&self) -> bool {
        self.bytes.get(1) == Some(&sysex::ROLAND_ID)
            && self.bytes.get(3..6) == Some(&sysex::MODEL_ID[..])
            && self.bytes.get(6) == Some(&sysex::CMD_RQ1)
    }
}

/// The device addresses a DT1 of `len` data bytes at `address` writes.
pub fn dt1_span(address: &Address, len: usize) -> Range<u32> {
    let start = address.value();
    start..start + len as u32
}

/// What a queued write means for a new one that comes after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coalesce {
    /// The new write covers it and may take its place.
    Replace,
    /// It is unrelated: look further back.
    PassOver,
    /// Nothing before it may be touched: the new write would move across a
    /// write it overlaps or a select, or across a message that is not a
    /// DT1.
    Stop,
}

/// The rule by which a new write of `new` coalesces into the queue: asked
/// of each queued item from the newest back, with the addresses `queued`
/// writes (`None` if it is not a DT1). [`DeviceState::send_dt1`] applies it
/// to its own queue, and so can any queue of writes in front of it.
pub fn coalesce(new: &Range<u32>, queued: Option<&Range<u32>>) -> Coalesce {
    match queued {
        Some(q) if new.start <= q.start && q.end <= new.end => Coalesce::Replace,
        Some(q) if !(touches_select(new) || touches_select(q) || overlaps(new, q)) => {
            Coalesce::PassOver
        }
        _ => Coalesce::Stop,
    }
}

/// Whether two address ranges share an address.
fn overlaps(a: &Range<u32>, b: &Range<u32>) -> bool {
    a.start < b.end && b.start < a.end
}

/// Whether `span` holds a Part tone select (bank MSB, LSB, PC) or the
/// Studio Set select. Those load a tone or set that resets the fields
/// written before them, so a write must not move across one.
fn touches_select(span: &Range<u32>) -> bool {
    let overlaps = |first: u32, last: u32| span.start <= last && first < span.end;
    if overlaps(
        params::SETUP_STUDIO_SET_BS_MSB.value(),
        params::SETUP_STUDIO_SET_PC.value(),
    ) {
        return true;
    }
    const STRIDE: u32 = params::part_address(1, part::TONE_BANK_MSB).value()
        - params::part_address(0, part::TONE_BANK_MSB).value();
    let first = params::part_address(0, part::TONE_BANK_MSB).value();
    let last = params::part_address(0, part::TONE_PC).value();
    let parts = u32::from(DeviceState::NUM_PARTS);
    let from = span.start.saturating_sub(last) / STRIDE;
    let to = (span.end.saturating_sub(first).div_ceil(STRIDE)).min(parts);
    (from..to).any(|n| overlaps(first + n * STRIDE, last + n * STRIDE))
}

/// The address whose [`Address::value`] is `value`.
fn address_at(value: u32) -> Address {
    Address::from_value(value).expect("an address fits in 28 bits")
}

/// A tone select (a Part's bank MSB, LSB and PC) or the Studio Set select
/// that a write touches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectHit {
    /// The Part, or `None` for the Studio Set select.
    pub part: Option<u8>,
    /// The write covers all three bytes of the select.
    pub whole: bool,
}

/// The selects a write of `len` bytes at `address` touches, by address.
pub fn selects(address: &Address, len: usize) -> Vec<SelectHit> {
    let span = dt1_span(address, len);
    select_ranges(&span)
        .into_iter()
        .map(|(range, part)| SelectHit {
            part,
            whole: span.start <= range.start && range.end <= span.end,
        })
        .collect()
}

/// The select ranges `span` overlaps, by address, with their Part.
fn select_ranges(span: &Range<u32>) -> Vec<(Range<u32>, Option<u8>)> {
    let mut selects = vec![(
        params::SETUP_STUDIO_SET_BS_MSB.value()..params::SETUP_STUDIO_SET_PC.value() + 1,
        None,
    )];
    for part_idx in 0..DeviceState::NUM_PARTS {
        let first = params::part_address(part_idx, part::TONE_BANK_MSB).value();
        let last = params::part_address(part_idx, part::TONE_PC).value();
        selects.push((first..last + 1, Some(part_idx)));
    }
    selects.retain(|(range, _)| overlaps(range, span));
    selects.sort_by_key(|(range, _)| range.start);
    selects
}

/// What a [`DeviceState::write_dt1`] did besides queueing data.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalWrite {
    /// The Parts whose tone it selected, in order.
    pub tones: Vec<u8>,
    /// Whether it selected a Studio Set.
    pub studio_set: bool,
}

/// A part's SN Synth Tone being read from the device: the tone it was
/// requested for, the blocks so far, and how often each block was asked
/// again.
struct SnsToneLoad {
    /// The part's (bank MSB, bank LSB, PC) when the load started.
    tone: (u8, u8, u8),
    blocks: SnSynthToneBlocks,
    retries: [u8; SnsBlock::ALL.len()],
}

/// A mixer block being read from the device.
struct MixerRead {
    block: MixerBlock,
    address: Address,
    retries: u8,
}

/// The request tracker key of the mixer read at `address`; distinct from
/// SN Synth block keys, whose Common block starts at a tone name address.
fn mixer_request_key(address: &Address) -> String {
    format!("mixer:{address}")
}

/// The request tracker key of `part`'s `block` request.
fn sns_request_key(part: u8, block: SnsBlock) -> String {
    format!("rq1:{}", block.address(part))
}

/// The state value a [`MixerField`] writes.
enum Slot<'a> {
    /// A byte value.
    Byte(&'a mut u8),
    /// A switch or mute.
    Flag(&'a mut bool),
}

/// The state value `field` writes in `scope`, or `None` if the field is
/// not in the scope. Indices must already be in range
/// ([`mixer_field_address`] checks them).
fn mixer_slot(state: &mut MixerState, scope: MixerScope, field: MixerField) -> Option<Slot<'_>> {
    use MixerField as F;
    use Slot::{Byte, Flag};
    Some(match scope {
        MixerScope::Part(part) => {
            let part = usize::from(part);
            let p = &mut state.parts[part];
            match field {
                F::PartLevel => Byte(&mut p.level),
                F::PartPan => Byte(&mut p.pan),
                F::PartMute => Flag(&mut p.muted),
                F::PartChorusSend => Byte(&mut p.chorus_send),
                F::PartReverbSend => Byte(&mut p.reverb_send),
                F::PartOutputAssign => Byte(&mut p.output_assign),
                F::PartReceiveChannel => Byte(&mut p.receive_channel),
                F::SurroundLr | F::SurroundFb | F::SurroundWidth | F::SurroundAmbienceSend => {
                    surround_slot(&mut state.surround.parts[part], field)?
                }
                _ => eq_slot(&mut p.eq, field)?,
            }
        }
        MixerScope::Ext => match field {
            F::ExtLevel => Byte(&mut state.ext_level),
            F::ExtChorusSend => Byte(&mut state.ext_chorus_send),
            F::ExtReverbSend => Byte(&mut state.ext_reverb_send),
            F::ExtMute => Flag(&mut state.ext_muted),
            _ => surround_slot(&mut state.surround.ext, field)?,
        },
        MixerScope::Master => match field {
            F::MasterLevel => Byte(&mut state.master_level),
            _ => eq_slot(&mut state.master_eq, field)?,
        },
        MixerScope::CompEqUnit { unit, .. } => {
            let unit = usize::from(unit);
            if field == F::CompOutputAssign {
                return Some(Byte(&mut state.drum_comp_eq.output_assigns[unit]));
            }
            let u = &mut state.drum_comp_eq.units[unit];
            match field {
                F::CompSwitch => Flag(&mut u.comp_switch),
                F::CompAttack => Byte(&mut u.comp_attack),
                F::CompRelease => Byte(&mut u.comp_release),
                F::CompThreshold => Byte(&mut u.comp_threshold),
                F::CompRatio => Byte(&mut u.comp_ratio),
                F::CompOutputGain => Byte(&mut u.comp_output_gain),
                F::EqSwitch => Flag(&mut u.eq_switch),
                F::EqLowFreq => Byte(&mut u.eq_low_freq),
                F::EqLowGain => Byte(&mut u.eq_low_gain),
                F::EqMidFreq => Byte(&mut u.eq_mid_freq),
                F::EqMidGain => Byte(&mut u.eq_mid_gain),
                F::EqMidQ => Byte(&mut u.eq_mid_q),
                F::EqHighFreq => Byte(&mut u.eq_high_freq),
                F::EqHighGain => Byte(&mut u.eq_high_gain),
                _ => return None,
            }
        }
        MixerScope::Common => match field {
            F::ChorusSwitch
            | F::ChorusType
            | F::ChorusLevel
            | F::ChorusOutputAssign
            | F::ChorusOutputSelect => fx_slot(&mut state.chorus, field)?,
            F::ReverbSwitch | F::ReverbType | F::ReverbLevel | F::ReverbOutputAssign => {
                fx_slot(&mut state.reverb, field)?
            }
            F::SoloPart => Byte(&mut state.solo_part),
            F::DrumCompEqSwitch => Flag(&mut state.drum_comp_eq.enabled),
            F::DrumCompEqPart => Byte(&mut state.drum_comp_eq.part),
            F::SurroundSwitch => Flag(&mut state.surround.enabled),
            F::SurroundRoomType => Byte(&mut state.surround.room_type),
            F::SurroundRoomSize => Byte(&mut state.surround.room_size),
            F::SurroundDepth => Byte(&mut state.surround.depth),
            F::SurroundAmbienceLevel => Byte(&mut state.surround.ambience_level),
            F::SurroundAmbienceTime => Byte(&mut state.surround.ambience_time),
            F::SurroundAmbienceDensity => Byte(&mut state.surround.ambience_density),
            F::SurroundAmbienceHfDamp => Byte(&mut state.surround.ambience_hf_damp),
            _ => return None,
        },
    })
}

/// The [`SurroundPartState`] value a part's (or the Ext Part's) surround
/// field writes.
fn surround_slot(position: &mut SurroundPartState, field: MixerField) -> Option<Slot<'_>> {
    use MixerField as F;
    Some(Slot::Byte(match field {
        F::SurroundLr => &mut position.lr,
        F::SurroundFb => &mut position.fb,
        F::SurroundWidth => &mut position.width,
        F::SurroundAmbienceSend => &mut position.ambience_send,
        _ => return None,
    }))
}

/// The [`FxState`] value a Chorus or Reverb Studio Set common field writes,
/// in its own block's state. The Chorus keeps its Output Assign apart from
/// its Output Select (`output`); the Reverb's one output, its assign, is
/// `output`.
fn fx_slot(fx: &mut FxState, field: MixerField) -> Option<Slot<'_>> {
    use MixerField as F;
    use Slot::{Byte, Flag};
    Some(match field {
        F::ChorusSwitch | F::ReverbSwitch => Flag(&mut fx.enabled),
        F::ChorusType | F::ReverbType => Byte(&mut fx.fx_type),
        F::ChorusLevel | F::ReverbLevel => Byte(&mut fx.level),
        F::ChorusOutputAssign => Byte(&mut fx.output_assign),
        F::ChorusOutputSelect | F::ReverbOutputAssign => Byte(&mut fx.output),
        _ => return None,
    })
}

/// The raw value of Chorus or Reverb Studio Set common `field` in `fx`, its
/// own block's state (a switch reads 0 or 1), or `None` for a field of
/// neither block.
pub fn mixer_fx_value(field: MixerField, fx: &FxState) -> Option<u8> {
    let mut fx = fx.clone();
    fx_slot(&mut fx, field).map(|slot| match slot {
        Slot::Byte(byte) => *byte,
        Slot::Flag(flag) => u8::from(*flag),
    })
}

/// The [`EqState`] value an EQ field writes.
fn eq_slot(eq: &mut EqState, field: MixerField) -> Option<Slot<'_>> {
    use MixerField as F;
    use Slot::{Byte, Flag};
    Some(match field {
        F::EqSwitch => Flag(&mut eq.enabled),
        F::EqLowFreq => Byte(&mut eq.low_freq),
        F::EqLowGain => Byte(&mut eq.low_gain),
        F::EqMidFreq => Byte(&mut eq.mid_freq),
        F::EqMidGain => Byte(&mut eq.mid_gain),
        F::EqMidQ => Byte(&mut eq.mid_q),
        F::EqHighFreq => Byte(&mut eq.high_freq),
        F::EqHighGain => Byte(&mut eq.high_gain),
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// DeviceState
// ---------------------------------------------------------------------------

/// High-level state machine for INTEGRA-7 communication.
///
/// Owns the mixer state, send queue with coalescing/throttle, and echo
/// suppression.  All methods are synchronous and return outbound messages
/// rather than performing I/O.
pub struct DeviceState {
    device_id: u8,
    state: MixerState,
    queue: Vec<QueuedMessage>,
    last_send_time: f64,
    /// Timestamps of recently sent DT1 messages, keyed by address hex.
    echo_tracker: HashMap<String, f64>,
    /// Loaded Expansion slots, or `None` while unknown.
    expansion_slots: Option<ExpansionSlots>,
    /// The running Expansion load; the send queue is held while set.
    load: Option<LoadMachine>,
    /// Each part's SN Synth Tone, by part index, once a load started.
    sns_tones: HashMap<u8, SnsToneLoad>,
    /// Mixer blocks being read (see [`load_mixer`](Self::load_mixer)).
    mixer_reads: Vec<MixerRead>,
    /// Mixer blocks whose read gave up, or that nothing could build a read
    /// for (see [`queue_mixer_reads`](Self::queue_mixer_reads)).
    mixer_failed: Vec<MixerBlock>,
    /// Mixer reads that were dropped after their request left: the address,
    /// the size and when it was sent. The reply is still on its way.
    stale_replies: Vec<(Address, usize, f64)>,
    /// The reads sent and not yet answered, and what a write since made stale
    /// in each (see [`fresh_reply`](Self::fresh_reply)).
    sent_reads: SentReads,
    /// Sent SN Synth block and mixer requests awaiting their reply.
    requests: RequestTracker,
    /// The DT1s queued since [`take_writes`](Self::take_writes), while
    /// [`record_writes`](Self::record_writes) is on.
    writes: Option<VecDeque<QueuedWrite>>,
}

/// The most [`QueuedWrite`]s kept for a caller that does not take them: the
/// oldest go first.
pub const WRITE_LOG_LIMIT: usize = 1024;

/// A DT1 as it was queued: where it writes and what.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedWrite {
    /// The first address written.
    pub address: Address,
    /// The bytes written from there.
    pub data: Vec<u8>,
}

/// Why an Expansion load can't start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum LoadError {
    /// The current slots are unknown; read them first.
    #[error("Expansion slots are unknown; read them first")]
    SlotsUnknown,
    /// Another load is running.
    #[error("an Expansion load is already running")]
    Busy,
}

impl DeviceState {
    /// Create a new device state with the given SysEx device ID.
    pub fn new(device_id: u8) -> Self {
        Self {
            device_id,
            state: MixerState::default(),
            queue: Vec::new(),
            last_send_time: -THROTTLE_MS,
            echo_tracker: HashMap::new(),
            expansion_slots: None,
            load: None,
            sns_tones: HashMap::new(),
            mixer_reads: Vec::new(),
            mixer_failed: Vec::new(),
            stale_replies: Vec::new(),
            sent_reads: SentReads::default(),
            requests: RequestTracker::new(),
            writes: None,
        }
    }

    /// Start (or stop) logging the DT1s this state queues, for a caller that
    /// reacts to the writes as they are made rather than as they are paced
    /// out (the plugin editor's host gestures). Stopping drops the log.
    pub fn record_writes(&mut self, on: bool) {
        self.writes = on.then(VecDeque::new);
    }

    /// The DT1s queued since the last call, oldest first, each as it was
    /// queued (before coalescing and splitting into packets): empty unless
    /// [`record_writes`](Self::record_writes) is on. At most
    /// [`WRITE_LOG_LIMIT`] are kept.
    pub fn take_writes(&mut self) -> Vec<QueuedWrite> {
        self.writes
            .as_mut()
            .map(|log| std::mem::take(log).into())
            .unwrap_or_default()
    }

    /// Whether any DT1 is logged, for a caller that polls
    /// ([`take_writes`](Self::take_writes) would give something).
    pub fn has_writes(&self) -> bool {
        self.writes.as_ref().is_some_and(|log| !log.is_empty())
    }

    /// The type of `part`'s MFX, if this state wrote it (a type change, the
    /// header's Type field), read it (a mixer load) or was told it
    /// ([`note_mfx_type`](Self::note_mfx_type)) since the Part's tone last
    /// changed: the Part's [`PartState::mfx_type`](crate::state::PartState::mfx_type).
    pub fn mfx_type(&self, part: u8) -> Option<u8> {
        self.state.parts.get(usize::from(part))?.mfx_type
    }

    /// Record the type of `part`'s MFX, as a caller read it from the device.
    /// A `part` out of range is ignored.
    pub fn note_mfx_type(&mut self, part: u8, mfx_type: u8) {
        if let Some(p) = self.state.parts.get_mut(usize::from(part)) {
            p.mfx_type = Some(mfx_type);
        }
    }

    /// The SysEx device ID this state addresses.
    pub fn device_id(&self) -> u8 {
        self.device_id
    }

    /// Read-only access to the current mixer state.
    pub fn state(&self) -> &MixerState {
        &self.state
    }

    /// Mutable access to the mixer state (for direct patching during load).
    pub fn state_mut(&mut self) -> &mut MixerState {
        &mut self.state
    }

    // -----------------------------------------------------------------------
    // Expansion slots
    // -----------------------------------------------------------------------

    /// The loaded Expansion slots, or `None` while unknown.
    pub fn expansion_slots(&self) -> Option<&ExpansionSlots> {
        self.expansion_slots.as_ref()
    }

    /// Build the RQ1 that reads the Expansion slots.
    pub fn build_expansion_slots_request(&self) -> Vec<u8> {
        expansion_slots::build_read_request(self.device_id)
    }

    /// Record the slots a slot read answered.
    pub fn set_expansion_slots(&mut self, slots: ExpansionSlots) {
        self.expansion_slots = Some(slots);
    }

    /// Record that a slot read got no answer: the slots are unknown.
    pub fn expansion_slots_timed_out(&mut self) {
        self.expansion_slots = None;
    }

    /// Whether `expansion` is loaded, or `None` while the slots are unknown.
    pub fn is_loaded(&self, expansion: &Expansion) -> Option<bool> {
        self.expansion_slots.map(|slots| slots.contains(expansion))
    }

    /// Feed a DT1 that may concern the Expansion slots: a load reply, or a
    /// slot read answer. Returns `true` if it did.
    pub fn handle_expansion_dt1(&mut self, address: &Address, data: &[u8], now_ms: f64) -> bool {
        if let Some(load) = &mut self.load
            && load.on_dt1(address, data, now_ms)
        {
            return true;
        }
        let Some(reply) = expansion_slots::parse_read_reply(address, data) else {
            return false;
        };
        self.expansion_slots = reply.ok();
        true
    }

    /// Start loading `target` into the Expansion slots.
    ///
    /// Holds the send queue until the load is over. Drive it with
    /// [`next_load_action`](Self::next_load_action).
    pub fn start_expansion_load(&mut self, target: ExpansionSlots) -> Result<(), LoadError> {
        if self.load.is_some() {
            return Err(LoadError::Busy);
        }
        let current = self.expansion_slots.ok_or(LoadError::SlotsUnknown)?;
        self.load = Some(LoadMachine::new(self.device_id, current, target));
        Ok(())
    }

    /// What loading `target` over the current slots would change, given the
    /// Parts' current tone banks.
    pub fn plan_expansion_load(&self, target: &ExpansionSlots) -> Result<LoadPlan, LoadError> {
        let current = self.expansion_slots.ok_or(LoadError::SlotsUnknown)?;
        Ok(expansion_load::plan(&current, target, &self.part_banks()))
    }

    /// Parts (1-based) whose current tone comes from `expansion`.
    pub fn parts_using_expansion(&self, expansion: &Expansion) -> Vec<u8> {
        expansion_load::parts_using(expansion, &self.part_banks())
    }

    /// The slot (0 = A) to stage another Expansion into over `slots`: an
    /// OFF slot, else one whose Expansion no current Part uses, else A.
    pub fn preselect_expansion_slot(&self, slots: &ExpansionSlots) -> usize {
        expansion_load::preselect_slot(slots, &self.part_banks())
    }

    /// Each Part's tone bank (MSB, LSB), Part 1 first.
    fn part_banks(&self) -> Vec<(u8, u8)> {
        self.state
            .parts
            .iter()
            .map(|p| (p.tone_bank_msb, p.tone_bank_lsb))
            .collect()
    }

    /// The running load's target, if a load is running.
    pub fn expansion_load_target(&self) -> Option<&ExpansionSlots> {
        self.load.as_ref().map(LoadMachine::target)
    }

    /// The next step of the running load, or `None` if none runs.
    ///
    /// `Send` and `Poll` bytes go out at once, bypassing the held queue.
    /// On `Done` the slots are updated (unknown after a timeout) and the
    /// queue is released.
    ///
    /// A `Send` or `Poll` due within the SysEx throttle of the previous
    /// send is deferred: a `Wait` until the throttle elapses comes back
    /// instead.
    pub fn next_load_action(&mut self, now_ms: f64) -> Option<LoadAction> {
        let load = self.load.as_mut()?;
        let mut next = load.clone();
        let action = next.next_action(now_ms);
        if let LoadAction::Send(_) | LoadAction::Poll(_) = action {
            let since_send = now_ms - self.last_send_time;
            if since_send < THROTTLE_MS {
                return Some(LoadAction::Wait(THROTTLE_MS - since_send));
            }
            self.last_send_time = now_ms;
        }
        *load = next;
        if let LoadAction::Done(outcome) = action {
            self.load = None;
            match outcome {
                LoadOutcome::NoOp => {}
                LoadOutcome::Loaded(slots) | LoadOutcome::Failed(slots) => {
                    self.expansion_slots = Some(slots);
                }
                LoadOutcome::TimedOut => self.expansion_slots = None,
            }
        }
        Some(action)
    }

    // -----------------------------------------------------------------------
    // Send queue
    // -----------------------------------------------------------------------

    /// Queue a DT1 message. It replaces (coalesces) a queued DT1 in place
    /// only if it covers that DT1's whole range, and no message queued
    /// after that one overlaps the new range or selects a Part tone or a
    /// Studio Set. Otherwise it goes after every other queued message, so
    /// the device ends up in the state the writes describe, in queue order.
    ///
    /// Either way it goes ahead of the reads (RQ1s: the mixer load's, the SN
    /// Synth Tone's, a caller's) queued after the last other message: an
    /// edit made during a load does not wait for the load, and a read it
    /// overtakes reads the edited value. It never moves past another DT1, a
    /// select or a raw message that is not a read. The reply to a mixer or
    /// SN Synth read sent before the edit keeps the edited bytes (see
    /// [`handle_dt1`](Self::handle_dt1)).
    ///
    /// Data longer than one message is split into DT1s at consecutive
    /// addresses. Cuts fall on multiples of 4 bytes from `address`, so a
    /// 4-byte nibblized value that starts on such a multiple stays whole.
    pub fn send_dt1(&mut self, address: &Address, data: &[u8]) {
        if data.len() > sysex::MAX_DT1_DATA {
            for (i, chunk) in data.chunks(CHUNK).enumerate() {
                let offset = DataSize::from_value((i * CHUNK) as u32)
                    .expect("a payload offset fits in 28 bits");
                self.send_dt1(&address.offset(*offset.as_bytes()), chunk);
            }
            return;
        }
        if let Some(log) = &mut self.writes {
            if log.len() >= WRITE_LOG_LIMIT {
                log.pop_front();
            }
            log.push_back(QueuedWrite {
                address: *address,
                data: data.to_vec(),
            });
        }
        let bytes = sysex::build_dt1(self.device_id, address, data);
        let key = format!("dt1:{address}");

        let span = dt1_span(address, data.len());

        // Queued DT1s the new one may replace: it covers them and nothing
        // after them (but other replaced DT1s and reads, which it overtakes)
        // overlaps it, selects, or is not a DT1. A new write touching a
        // select replaces only what nothing else follows.
        let mut replaced = Vec::new();
        for (i, m) in self.queue.iter().enumerate().rev() {
            if m.is_read() {
                // A read the write overtakes: it reads the written value.
                continue;
            }
            match coalesce(&span, m.span.as_ref()) {
                Coalesce::Replace => replaced.push(i),
                Coalesce::PassOver => {}
                Coalesce::Stop => break,
            }
        }
        replaced.reverse();

        let message = QueuedMessage {
            key,
            bytes,
            tracked: false,
            span: Some(span),
        };
        let Some((&first, rest)) = replaced.split_first() else {
            // Ahead of the reads queued after the last other message, so an
            // edit made during a load does not wait for its reads.
            let at = (self.queue.iter())
                .rposition(|m| !m.is_read())
                .map_or(0, |i| i + 1);
            self.queue.insert(at, message);
            return;
        };
        for &i in rest.iter().rev() {
            self.queue.remove(i);
        }
        self.queue[first] = message;
    }

    /// Queue a raw SysEx message (non-DT1, e.g. catalog queries).
    ///
    /// Raw bytes are not split: callers keep each message within
    /// [`sysex::MAX_MESSAGE_LEN`].
    pub fn send_raw(&mut self, key: &str, bytes: Vec<u8>) {
        debug_assert!(
            bytes.len() <= sysex::MAX_MESSAGE_LEN,
            "raw message of {} bytes exceeds the packet limit",
            bytes.len()
        );
        self.queue.push(QueuedMessage {
            key: key.to_string(),
            bytes,
            tracked: false,
            span: None,
        });
    }

    /// Queue a raw SysEx message to go out before everything already queued.
    /// It is still paced: it leaves when the throttle allows, and its send
    /// time counts for the next message. For a message that must precede the
    /// queue, such as an Identity Request that settles the device ID.
    pub fn send_raw_first(&mut self, key: &str, bytes: Vec<u8>) {
        debug_assert!(
            bytes.len() <= sysex::MAX_MESSAGE_LEN,
            "raw message of {} bytes exceeds the packet limit",
            bytes.len()
        );
        self.queue.insert(
            0,
            QueuedMessage {
                key: key.to_string(),
                bytes,
                tracked: false,
                span: None,
            },
        );
    }

    /// Drain the next outbound message if the throttle window has elapsed.
    ///
    /// `now_ms` is a monotonic timestamp in milliseconds. Before draining,
    /// SN Synth block and mixer requests whose reply timed out are queued
    /// again (see [`load_sns_tone`](Self::load_sns_tone) and
    /// [`load_mixer`](Self::load_mixer)).
    ///
    /// Returns `None` if the queue is empty, the throttle hasn't elapsed, or
    /// an Expansion load holds the queue.
    pub fn drain(&mut self, now_ms: f64) -> Option<Vec<u8>> {
        if self.load.is_some() {
            return None;
        }
        self.retry_requests(now_ms);
        if self.queue.is_empty() || now_ms - self.last_send_time < THROTTLE_MS {
            return None;
        }
        let msg = self.queue.remove(0);
        self.last_send_time = now_ms;
        // Start this DT1's echo window now that it has actually left.
        if let Some(addr) = msg.key.strip_prefix("dt1:") {
            self.echo_tracker.insert(addr.to_string(), now_ms);
        }
        self.sent_reads.sent(&msg.bytes, now_ms, REPLY_TIMEOUT_MS);
        if msg.tracked {
            self.requests.register_request(msg.key, now_ms);
        }

        Some(msg.bytes)
    }

    /// The monotonic time (ms, the clock of `drain`) the state next has work
    /// without further input, or `None` if it has none. A time at or before
    /// `now_ms` means work is due: call [`drain`](Self::drain) and
    /// [`next_load_action`](Self::next_load_action).
    ///
    /// - During an Expansion load (which holds the queue): the load's next
    ///   poll or timeout, no earlier than the throttle allows a send; at
    ///   once if the load is over.
    /// - Otherwise: when the throttle lets the next queued message go, and
    ///   when the earliest unanswered tracked read is sent again.
    pub fn next_deadline(&self) -> Option<f64> {
        let throttle = self.last_send_time + THROTTLE_MS;
        if let Some(load) = &self.load {
            // A finished load only needs collecting; a step to send waits
            // for the throttle.
            return Some(if load.outcome().is_some() {
                f64::NEG_INFINITY
            } else {
                load.next_deadline().max(throttle)
            });
        }
        let send = (!self.queue.is_empty()).then_some(throttle);
        let retry = self.requests.next_expiry(REPLY_TIMEOUT_MS);
        match (send, retry) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Returns `true` if there are queued messages waiting to be sent.
    pub fn has_pending(&self) -> bool {
        !self.queue.is_empty()
    }

    // -----------------------------------------------------------------------
    // Echo suppression
    // -----------------------------------------------------------------------

    fn is_suppressed(&mut self, address: &Address, now_ms: f64) -> bool {
        let key = format!("{address}");
        if let Some(&ts) = self.echo_tracker.get(&key) {
            if now_ms - ts < ECHO_SUPPRESS_MS {
                return true;
            }
            self.echo_tracker.remove(&key);
        }
        false
    }

    // -----------------------------------------------------------------------
    // Incoming DT1 handling
    // -----------------------------------------------------------------------

    /// Process an incoming DT1 message and update state.
    ///
    /// The reply to a mixer or SN Synth block read keeps the bytes written
    /// since that read was sent (or still queued): the device answered with
    /// the value from before the write.
    ///
    /// Returns `true` if the state was changed.
    pub fn handle_dt1(&mut self, address: &Address, data: &[u8], now_ms: f64) -> bool {
        // A block reply is never an echo of a single-parameter edit.
        if self.handle_sns_block(address, data) || self.handle_mixer_reply(address, data) {
            return true;
        }
        self.finish_dt1(address, data, now_ms)
    }

    /// Like [`handle_dt1`], but a DT1 that no read of this state matches
    /// still has its Part tone selects taken: the Device service relays what
    /// the device tells it to its raw clients (a browser over its WebSocket,
    /// a plugin editor over its bridge), so a Part's dump arrives here after
    /// a Program Change changed its tone on the device, matching no read
    /// this state made. See [`take_reported_select`].
    pub fn handle_relayed_dt1(&mut self, address: &Address, data: &[u8], now_ms: f64) -> bool {
        // A block reply is never an echo of a single-parameter edit.
        if self.handle_sns_block(address, data)
            || self.handle_mixer_reply(address, data)
            || self.take_reported_select(address, data)
        {
            return true;
        }
        self.finish_dt1(address, data, now_ms)
    }

    /// The rest of an incoming DT1 after no block read claimed it: a value
    /// the device echoes of a parameter this state wrote is dropped, and a
    /// single Part parameter is cached.
    fn finish_dt1(&mut self, address: &Address, data: &[u8], now_ms: f64) -> bool {
        if self.is_suppressed(address, now_ms) {
            return false;
        }
        if data.is_empty() {
            return false;
        }
        // One parameter: its first byte, or both nibbles of Portamento Time.
        if let Some((part, field, 0)) = part_settings::locate(address)
            && data.len() == field.width()
        {
            let settings = &mut self.state.parts[usize::from(part)].settings;
            for (i, byte) in data.iter().enumerate() {
                settings.set_byte(field, i, *byte);
            }
            return true;
        }
        self.cache_part_param(address, data[0])
    }

    /// Update the cached Part parameter (level, pan, mute, output assign,
    /// or a byte of a [`PartSetting`]) at `address` to `value`. Returns
    /// whether `address` is one.
    fn cache_part_param(&mut self, address: &Address, value: u8) -> bool {
        if let Some((part, field, byte)) = part_settings::locate(address) {
            self.state.parts[usize::from(part)]
                .settings
                .set_byte(field, byte, value);
            return true;
        }
        for part_idx in 0..Self::NUM_PARTS {
            let part = &mut self.state.parts[part_idx as usize];
            if *address == params::part_address(part_idx, part::LEVEL) {
                part.level = value;
            } else if *address == params::part_address(part_idx, part::PAN) {
                part.pan = value;
            } else if *address == params::part_address(part_idx, part::MUTE) {
                part.muted = value == 1;
            } else if *address == params::part_address(part_idx, part::OUTPUT_ASSIGN) {
                part.output_assign = value;
            } else {
                continue;
            }
            return true;
        }
        false
    }

    /// Write `data` at `address` on behalf of a client: the DT1 is queued
    /// like [`send_dt1`](Self::send_dt1) and the cache takes it at once, as
    /// the setters do. Unlike [`handle_dt1`](Self::handle_dt1), which takes
    /// what the device says, it is never taken for an echo (so a fader moved
    /// twice within the echo window lands twice) and never for a reply.
    ///
    /// A write that touches a Part's tone select or the Studio Set select
    /// goes through [`change_part_tone`](Self::change_part_tone) or
    /// [`switch_studio_set`](Self::switch_studio_set), so the state that
    /// depends on the tone (the Comp+EQ kit, the mixer reads) follows. A
    /// partial select write takes the other bytes from the state. The bytes
    /// of `data` before, between and after selects are written as data.
    pub fn write_dt1(&mut self, address: &Address, data: &[u8]) -> LocalWrite {
        let span = dt1_span(address, data.len());
        let selects = select_ranges(&span);

        let mut done = LocalWrite::default();
        let mut cursor = span.start;
        for (range, part_idx) in selects {
            self.write_piece(&span, data, cursor..range.start.max(cursor));
            let (from, to) = (range.start.max(span.start), range.end.min(span.end));
            let mut bytes = match part_idx {
                Some(p) => {
                    let part = &self.state.parts[p as usize];
                    [part.tone_bank_msb, part.tone_bank_lsb, part.tone_pc]
                }
                None => [85, 0, self.state.studio_set_pc],
            };
            for at in from..to {
                bytes[(at - range.start) as usize] = data[(at - span.start) as usize];
            }
            match part_idx {
                Some(p) => {
                    self.change_part_tone(p, bytes[0], bytes[1], bytes[2]);
                    done.tones.push(p);
                }
                None => {
                    self.switch_studio_set(bytes[2]);
                    done.studio_set = true;
                }
            }
            cursor = to;
        }
        self.write_piece(&span, data, cursor..span.end);
        done
    }

    /// Write `data` at `address` as plain data, selects included: the cache
    /// takes the Part parameters in it and the DT1 is queued, but a tone or
    /// Studio Set select in it is not acted on. For a write whose select
    /// bytes are only part of a select (see [`selects`]) that the caller
    /// cannot fill in.
    pub fn write_data(&mut self, address: &Address, data: &[u8]) {
        let span = dt1_span(address, data.len());
        self.write_piece(&span, data, span.clone());
    }

    /// Write the bytes of `data` (which starts at `span`) within `part` as
    /// plain data: cache them and queue them.
    fn write_piece(&mut self, span: &Range<u32>, data: &[u8], part: Range<u32>) {
        if part.start >= part.end {
            return;
        }
        let bytes = &data[(part.start - span.start) as usize..(part.end - span.start) as usize];
        let address = address_at(part.start);
        for (i, byte) in bytes.iter().enumerate() {
            self.cache_part_param(&address.offset([0, 0, 0, i as u8]), *byte);
        }
        self.send_dt1(&address, bytes);
    }

    // -----------------------------------------------------------------------
    // Convenience setters (mutate state + queue DT1)
    // -----------------------------------------------------------------------

    /// Number of parts on the INTEGRA-7.
    pub const NUM_PARTS: u8 = INTEGRA7.part_count;

    /// Set a part's level (0–127).
    ///
    /// # Panics
    /// Debug-asserts that `part` < [`Self::NUM_PARTS`].
    pub fn set_part_level(&mut self, part: u8, value: u8) {
        debug_assert!(part < Self::NUM_PARTS, "part index {part} out of range");
        self.state.parts[part as usize].level = value;
        let addr = params::part_address(part, part::LEVEL);
        self.send_dt1(&addr, &[value]);
    }

    /// Set a part's pan (0–127, 64=centre).
    ///
    /// # Panics
    /// Debug-asserts that `part` < [`Self::NUM_PARTS`].
    pub fn set_part_pan(&mut self, part: u8, value: u8) {
        debug_assert!(part < Self::NUM_PARTS, "part index {part} out of range");
        self.state.parts[part as usize].pan = value;
        let addr = params::part_address(part, part::PAN);
        self.send_dt1(&addr, &[value]);
    }

    /// Set a part's mute state.
    ///
    /// # Panics
    /// Debug-asserts that `part` < [`Self::NUM_PARTS`].
    pub fn set_part_mute(&mut self, part: u8, muted: bool) {
        debug_assert!(part < Self::NUM_PARTS, "part index {part} out of range");
        self.state.parts[part as usize].muted = muted;
        let addr = params::part_address(part, part::MUTE);
        self.send_dt1(&addr, &[u8::from(muted)]);
    }

    /// Toggle a part's mute state.
    ///
    /// # Panics
    /// Debug-asserts that `part` < [`Self::NUM_PARTS`].
    pub fn toggle_part_mute(&mut self, part: u8) {
        debug_assert!(part < Self::NUM_PARTS, "part index {part} out of range");
        let muted = !self.state.parts[part as usize].muted;
        self.set_part_mute(part, muted);
    }

    /// Set a part's chorus send level (0–127).
    ///
    /// # Panics
    /// Debug-asserts that `part` < [`Self::NUM_PARTS`].
    pub fn set_part_chorus_send(&mut self, part: u8, value: u8) {
        debug_assert!(part < Self::NUM_PARTS, "part index {part} out of range");
        self.state.parts[part as usize].chorus_send = value;
        let addr = params::part_address(part, part::CHORUS_SEND);
        self.send_dt1(&addr, &[value]);
    }

    /// Set a part's reverb send level (0–127).
    ///
    /// # Panics
    /// Debug-asserts that `part` < [`Self::NUM_PARTS`].
    pub fn set_part_reverb_send(&mut self, part: u8, value: u8) {
        debug_assert!(part < Self::NUM_PARTS, "part index {part} out of range");
        self.state.parts[part as usize].reverb_send = value;
        let addr = params::part_address(part, part::REVERB_SEND);
        self.send_dt1(&addr, &[value]);
    }

    /// Set a part's receive channel (0–15).
    ///
    /// # Panics
    /// Debug-asserts that `part` < [`Self::NUM_PARTS`].
    pub fn set_part_receive_channel(&mut self, part: u8, channel: u8) {
        debug_assert!(part < Self::NUM_PARTS, "part index {part} out of range");
        self.state.parts[part as usize].receive_channel = channel;
        let addr = params::part_address(part, part::RECEIVE_CHANNEL);
        self.send_dt1(&addr, &[channel]);
    }

    /// Set a part's output assign (0=A, 1=B, 2=C, 3=D, 4–11=1–8).
    ///
    /// # Panics
    /// Debug-asserts that `part` < [`Self::NUM_PARTS`].
    pub fn set_part_output_assign(&mut self, part: u8, value: u8) {
        debug_assert!(part < Self::NUM_PARTS, "part index {part} out of range");
        self.state.parts[part as usize].output_assign = value;
        let addr = params::part_address(part, part::OUTPUT_ASSIGN);
        self.send_dt1(&addr, &[value]);
    }

    /// Change a part's tone (bank select MSB + LSB + PC).
    ///
    /// This enqueues one DT1 for the tone bank MSB, LSB, and PC.
    ///
    /// # Panics
    /// Debug-asserts that `part` < [`Self::NUM_PARTS`].
    pub fn change_part_tone(&mut self, part: u8, msb: u8, lsb: u8, pc: u8) {
        debug_assert!(part < Self::NUM_PARTS, "part index {part} out of range");
        mixer_load::set_tone(&mut self.state.parts[part as usize], msb, lsb, pc);
        self.invalidate_sns_tone(part);

        // Reads of the old tone would undo the change: read the new one,
        // after the change is sent.
        let stale = self.stale_tone_reads(part);
        self.drop_tone_reads(&stale);
        // Sent after the stale reads left the queue, so that a select
        // queued before them can coalesce. One DT1: the three fields are
        // contiguous (see `tone_select_fields_are_contiguous`).
        let msb_addr = params::part_address(part, part::TONE_BANK_MSB);
        self.send_dt1(&msb_addr, &[msb, lsb, pc]);
        self.queue_new_tone_reads(part, msb, &stale);
    }

    /// Take the Part tone selects a DT1 reports without this state asking
    /// for them. After a Program Change changed a Part's tone on the device,
    /// the Device service reads the Part's dump and relays the reply to its
    /// raw clients (a browser over the service's WebSocket, a plugin editor
    /// over its bridge), so the new select arrives in a dump no read of this
    /// state matches. Only the select is taken — the rest of the dump is
    /// this state's own to read — and the reads of the old tone are dropped
    /// and the new tone's queued, as in [`change_part_tone`]. The Studio Set
    /// select is not taken: a Studio Set switch is followed by the service's
    /// own mixer load, whose Part dumps arrive here the same way. Returns
    /// whether a select changed the state.
    fn take_reported_select(&mut self, address: &Address, data: &[u8]) -> bool {
        if self.take_stale_reply(address, data.len()) {
            // The late answer to a read a tone change dropped: it is of the
            // tone before, so no select is taken from it either.
            return false;
        }
        let span = dt1_span(address, data.len());
        if !touches_select(&span) {
            return false;
        }
        let mut taken = false;
        for hit in selects(address, data.len()) {
            let Some(part) = hit.part else { continue };
            // A select written in part says nothing of the tone as a whole.
            if !hit.whole {
                continue;
            }
            let at =
                (params::part_address(part, part::TONE_BANK_MSB).value() - span.start) as usize;
            let [msb, lsb, pc] = [data[at], data[at + 1], data[at + 2]];
            let p = &self.state.parts[usize::from(part)];
            if (p.tone_bank_msb, p.tone_bank_lsb, p.tone_pc) == (msb, lsb, pc) {
                continue;
            }
            mixer_load::set_tone(&mut self.state.parts[usize::from(part)], msb, lsb, pc);
            self.invalidate_sns_tone(part);
            let stale = self.stale_tone_reads(part);
            self.drop_tone_reads(&stale);
            self.queue_new_tone_reads(part, msb, &stale);
            taken = true;
        }
        taken
    }

    /// The mixer reads in flight that read `part`'s tone: its dump, name,
    /// category or Comp+EQ block.
    fn stale_tone_reads(&self, part: u8) -> Vec<(MixerBlock, Address)> {
        self.mixer_reads
            .iter()
            .filter(|r| r.block.reads_tone_of(part))
            .map(|r| (r.block, r.address))
            .collect()
    }

    /// Drop `stale`, the reads of a tone the Part no longer holds, and their
    /// outstanding requests.
    fn drop_tone_reads(&mut self, stale: &[(MixerBlock, Address)]) {
        for (_, address) in stale {
            self.drop_mixer_read(address);
        }
    }

    /// Queue the reads that follow a Part's tone change to bank `msb`, in
    /// place of the dropped reads of the old one (`stale`, from
    /// [`Self::stale_tone_reads`]): the Part's dump again if its read is
    /// among them, else the new tone's name and category, and the drum
    /// kit's Comp+EQ block if that read is.
    fn queue_new_tone_reads(&mut self, part: u8, msb: u8, stale: &[(MixerBlock, Address)]) {
        let mut reads = if stale.iter().any(|(b, _)| *b == MixerBlock::Part(part)) {
            vec![MixerBlock::Part(part)]
        } else {
            MixerBlock::tone_reads(part, msb).to_vec()
        };
        if stale
            .iter()
            .any(|(b, _)| matches!(b, MixerBlock::CompEq { .. }))
            // A part that left the drum kit banks has no kit block to read;
            // queueing it anyway would report it failed.
            && params::comp_eq_block_address_for_bank(part, msb).is_some()
        {
            reads.push(MixerBlock::CompEq { part, msb });
        }
        self.queue_mixer_reads(reads);
    }

    /// Read `part`'s tone again after something other than this state changed
    /// it (a Program Change that reached the device by another route): the
    /// part's dump (its bank and PC, which then chain the name and category
    /// reads) and, if the part holds the Comp+EQ kit, the Comp+EQ block. The
    /// cached tone and the reads of the old one are dropped.
    ///
    /// # Panics
    /// Debug-asserts that `part` < [`Self::NUM_PARTS`].
    pub fn reread_part(&mut self, part: u8) {
        debug_assert!(part < Self::NUM_PARTS, "part index {part} out of range");
        self.invalidate_sns_tone(part);
        let stale: Vec<_> = (self.mixer_reads.iter())
            .filter(|r| r.block.reads_tone_of(part))
            .map(|r| r.address)
            .collect();
        for address in &stale {
            self.drop_mixer_read(address);
        }
        let mut reads = vec![MixerBlock::Part(part)];
        if self.state.drum_comp_eq.enabled && self.state.drum_comp_eq.part == part {
            // Its reply names the kit's bank, which the part's reply sets.
            reads.push(MixerBlock::DrumCompEqCommon);
        }
        self.queue_mixer_reads(reads);
    }

    /// Read all of `part`'s Studio Set Part block again, which a Part Init
    /// resets (`docs/midi/99-undocumented.md` §7): what
    /// [`reread_part`](Self::reread_part) reads, then the Part settings past
    /// the dump and the Part's Motional Surround position.
    ///
    /// # Panics
    /// Debug-asserts that `part` < [`Self::NUM_PARTS`].
    pub fn reread_part_block(&mut self, part: u8) {
        self.reread_part(part);
        self.queue_mixer_reads([
            MixerBlock::PartSettings(part),
            MixerBlock::PartSurround(part),
        ]);
    }

    /// Set a part's Temporary tone name (ASCII, truncated or space-padded
    /// to the device's 12 characters), e.g. before saving it to a user slot.
    ///
    /// Returns `false` and sends nothing if the part's bank MSB doesn't map
    /// to a known tone type.
    ///
    /// # Panics
    /// Debug-asserts that `part` < [`Self::NUM_PARTS`].
    pub fn rename_tone(&mut self, part: u8, name: &str) -> bool {
        debug_assert!(part < Self::NUM_PARTS, "part index {part} out of range");
        let p = &mut self.state.parts[part as usize];
        let Some(tone_type) = params::tone_type_from_bank_msb(p.tone_bank_msb) else {
            return false;
        };
        let data = encode_ascii_name(name, params::TONE_NAME_SIZE.value() as usize);
        p.tone_name = stored_name(&data);
        self.send_dt1(&params::tone_name_address(part, tone_type), &data);
        true
    }

    /// Set the Temporary Studio Set name (ASCII, truncated or space-padded
    /// to the device's 16 characters).
    pub fn rename_studio_set(&mut self, name: &str) {
        let data = encode_ascii_name(name, params::STUDIO_SET_NAME_SIZE.value() as usize);
        self.state.studio_set_name = stored_name(&data);
        self.send_dt1(&params::STUDIO_SET_NAME, &data);
    }

    /// Set the system master level (0–127).
    pub fn set_master_level(&mut self, value: u8) {
        self.state.master_level = value;
        self.send_dt1(&params::SYSTEM_MASTER_LEVEL, &[value]);
    }

    /// Build the RQ1 that reads all of System Common
    /// ([`system::parse_system_common`] parses its reply).
    pub fn build_system_common_request(&self) -> Vec<u8> {
        system::build_read_request(self.device_id)
    }

    /// Set a System Common field, sent nibblized when the field is. The
    /// edit lasts until power-off ([`system::VOLATILE_NOTICE`]).
    ///
    /// # Errors
    /// `value` is outside the field's range; nothing is sent.
    pub fn set_system_field(
        &mut self,
        field: SystemField,
        value: i32,
    ) -> Result<(), SystemValueOutOfRange> {
        let data = system::encode_value(field, value)?;
        self.send_dt1(&field.address(), &data);
        Ok(())
    }

    /// Set a chorus core parameter (type, level, output assign or output
    /// select, at the [`params::chorus`] offsets).
    pub fn set_chorus_param(&mut self, offset: u8, value: u8) {
        match offset {
            params::chorus::TYPE => self.state.chorus.fx_type = value,
            params::chorus::LEVEL => self.state.chorus.level = value,
            params::chorus::OUTPUT_ASSIGN => self.state.chorus.output_assign = value,
            params::chorus::OUTPUT_SELECT => self.state.chorus.output = value,
            _ => return,
        }
        let addr = params::chorus_address(offset);
        self.send_dt1(&addr, &[value]);
    }

    /// Toggle the chorus switch.
    pub fn toggle_chorus_switch(&mut self) {
        self.state.chorus.enabled = !self.state.chorus.enabled;
        self.send_dt1(
            &params::CHORUS_SWITCH,
            &[u8::from(self.state.chorus.enabled)],
        );
    }

    /// Write a nibblized chorus FX parameter.
    pub fn set_chorus_nib_param(&mut self, param_index: usize, value: i32) {
        if param_index < self.state.chorus.params.len() {
            self.state.chorus.params[param_index] = value;
        }
        let bytes = crate::state::parse::encode_nib_param(value);
        let offset = params::chorus::PARAM_BASE + (param_index as u8) * 4;
        let addr = params::chorus_address(offset);
        self.send_dt1(&addr, &bytes);
    }

    /// Set a reverb core parameter (type, level or output assign, at the
    /// [`params::reverb`] offsets).
    pub fn set_reverb_param(&mut self, offset: u8, value: u8) {
        match offset {
            params::reverb::TYPE => self.state.reverb.fx_type = value,
            params::reverb::LEVEL => self.state.reverb.level = value,
            params::reverb::OUTPUT_ASSIGN => self.state.reverb.output = value,
            _ => return,
        }
        let addr = params::reverb_address(offset);
        self.send_dt1(&addr, &[value]);
    }

    /// Toggle the reverb switch.
    pub fn toggle_reverb_switch(&mut self) {
        self.state.reverb.enabled = !self.state.reverb.enabled;
        self.send_dt1(
            &params::REVERB_SWITCH,
            &[u8::from(self.state.reverb.enabled)],
        );
    }

    /// Write a nibblized reverb FX parameter.
    pub fn set_reverb_nib_param(&mut self, param_index: usize, value: i32) {
        if param_index < self.state.reverb.params.len() {
            self.state.reverb.params[param_index] = value;
        }
        let bytes = crate::state::parse::encode_nib_param(value);
        let offset = params::reverb::PARAM_BASE + (param_index as u8) * 4;
        let addr = params::reverb_address(offset);
        self.send_dt1(&addr, &bytes);
    }

    /// Set external part level (0–127).
    pub fn set_ext_level(&mut self, value: u8) {
        self.state.ext_level = value;
        self.send_dt1(&params::EXT_PART_LEVEL, &[value]);
    }

    /// Toggle external part mute.
    pub fn toggle_ext_mute(&mut self) {
        self.state.ext_muted = !self.state.ext_muted;
        self.send_dt1(&params::EXT_PART_MUTE, &[u8::from(self.state.ext_muted)]);
    }

    /// Set the Solo Part (0=OFF, 1–16=solo that part).
    pub fn set_solo_part(&mut self, value: u8) {
        self.state.solo_part = value;
        self.send_dt1(&params::SOLO_PART, &[value]);
    }

    /// Toggle solo for a part (0-indexed).
    ///
    /// If the part is already soloed, turns solo off.
    /// Otherwise, solos that part (exclusive — only one at a time).
    pub fn toggle_solo(&mut self, part: u8) {
        if self.state.solo_part == part + 1 {
            self.set_solo_part(0);
        } else {
            self.set_solo_part(part + 1);
        }
    }

    /// Switch studio set by program change.
    ///
    /// Sends BS MSB=85, BS LSB=0, PC=pc.
    pub fn switch_studio_set(&mut self, pc: u8) {
        self.state.studio_set_pc = pc;
        for part in 0..Self::NUM_PARTS {
            self.invalidate_sns_tone(part);
        }
        // One DT1: the three fields are contiguous.
        self.send_dt1(&params::SETUP_STUDIO_SET_BS_MSB, &[85, 0, pc]);
    }

    // -----------------------------------------------------------------------
    // MFX
    // -----------------------------------------------------------------------

    /// Set instance `index` (the 0-based control slot for the per-control
    /// fields, 0 otherwise) of an MFX header field of a part's tone of type
    /// `tone_type`.
    pub fn set_mfx_header_param(
        &mut self,
        part: u8,
        tone_type: ToneType,
        field: crate::mfx::MfxHeaderField,
        index: u8,
        value: u8,
    ) -> Result<(), crate::mfx::MfxHeaderIndexError> {
        let offset = crate::mfx::mfx_header_offset(field, index)?;
        let addr = crate::mfx::mfx_address(part, tone_type, offset);
        if field == crate::mfx::MfxHeaderField::Type {
            self.note_mfx_type(part, value);
        }
        self.send_dt1(&addr, &[value]);
        Ok(())
    }

    /// Change the MFX type of a part's tone of type `tone_type`, and load the
    /// type's default parameters: the device keeps the old slot values when
    /// only the type byte changes. Also sets Control Assign 1–4 to OFF, since
    /// their values index the old type's destination list. Returns the new
    /// slot values, or `None` for an unknown type.
    pub fn set_mfx_type(
        &mut self,
        part: u8,
        tone_type: ToneType,
        mfx_type: u8,
    ) -> Option<[i32; crate::mfx::MFX_PARAM_COUNT]> {
        use crate::mfx::{MfxHeaderField, mfx_header_offset};
        let slots = crate::mfx_params::default_slots(mfx_type)?;
        self.note_mfx_type(part, mfx_type);
        self.send_dt1(&crate::mfx::mfx_address(part, tone_type, 0), &[mfx_type]);
        // Control Assign 1-4 back to OFF (each type has its own destination
        // list), then the 32 parameter slots right after them.
        let mut data = vec![0; MfxHeaderField::ControlAssign.count()];
        data.extend(slots.iter().flat_map(|&v| crate::mfx::encode_mfx_param(v)));
        let assign = mfx_header_offset(MfxHeaderField::ControlAssign, 0).ok()?;
        self.send_dt1(&crate::mfx::mfx_address(part, tone_type, assign), &data);
        Some(slots)
    }

    /// Set a nibblized MFX effect parameter (0-based index) of a part's tone
    /// of type `tone_type`.
    pub fn set_mfx_nib_param(
        &mut self,
        part: u8,
        tone_type: ToneType,
        param_index: u8,
        value: i32,
    ) {
        let bytes = crate::mfx::encode_mfx_param(value);
        let addr = crate::mfx::mfx_param_address(part, tone_type, param_index);
        self.send_dt1(&addr, &bytes);
    }

    /// Build an RQ1 to read the full MFX block of a part's tone of type
    /// `tone_type`.
    pub fn build_mfx_request(&self, part: u8, tone_type: ToneType) -> Vec<u8> {
        let addr = crate::mfx::tone_mfx_block_address(part, tone_type);
        sysex::build_rq1(self.device_id, &addr, &crate::mfx::MFX_BLOCK_SIZE)
    }

    // -----------------------------------------------------------------------
    // SN-S Tone Edit
    // -----------------------------------------------------------------------

    /// Set an SN-S Common field for a part, sent nibblized when the field
    /// is, in the cached tone too.
    pub fn set_sns_common_param(&mut self, part: u8, field: SnsCommonField, value: u16) {
        self.set_sns_bytes(part, SnsBlock::Common, field as u8, &field.encode(value));
    }

    /// Set an SN-S Partial field for a part, sent nibblized when the field
    /// is (e.g. the Wave Number), in the cached tone too.
    pub fn set_sns_partial_param(
        &mut self,
        part: u8,
        partial: u8,
        field: SnsPartialField,
        value: u16,
    ) {
        let bytes = field.encode(value);
        self.set_sns_bytes(part, SnsBlock::Partial(partial), field as u8, &bytes);
    }

    /// Send `bytes` at `offset` in `part`'s SN-S `block`, and patch the
    /// cached block with them.
    fn set_sns_bytes(&mut self, part: u8, block: SnsBlock, offset: u8, bytes: &[u8]) {
        let addr = block.address(part).offset([0x00, 0x00, 0x00, offset]);
        self.send_dt1(&addr, bytes);
        if let Some(load) = self.sns_tones.get_mut(&part) {
            load.blocks.patch(block, offset, bytes);
        }
    }

    /// Start reading `part`'s SN Synth Tone (Common and Partials) into the
    /// cache, unless it is already read or being read for the part's
    /// current tone. Returns whether a new read started.
    ///
    /// Requests whose reply doesn't arrive within a timeout are sent again
    /// by [`drain`](Self::drain), a bounded number of times. A tone change
    /// drops the cached tone and its outstanding requests.
    ///
    /// # Panics
    /// Debug-asserts that `part` < [`Self::NUM_PARTS`].
    pub fn load_sns_tone(&mut self, part: u8) -> bool {
        debug_assert!(part < Self::NUM_PARTS, "part index {part} out of range");
        let tone = self.part_tone(part);
        if self.sns_tones.get(&part).is_some_and(|l| l.tone == tone) {
            return false;
        }
        self.invalidate_sns_tone(part);
        self.sns_tones.insert(
            part,
            SnsToneLoad {
                tone,
                blocks: SnSynthToneBlocks::default(),
                retries: [0; SnsBlock::ALL.len()],
            },
        );
        for block in SnsBlock::ALL {
            self.queue_sns_request(part, block);
        }
        true
    }

    /// Drop `part`'s cached SN Synth Tone and read it again, as
    /// [`load_sns_tone`](Self::load_sns_tone) does. Editors call this on
    /// open, so a tone edited on the device's front panel since, or a read
    /// that ran out of retries, is read anew.
    ///
    /// # Panics
    /// Debug-asserts that `part` < [`Self::NUM_PARTS`].
    pub fn reload_sns_tone(&mut self, part: u8) {
        self.invalidate_sns_tone(part);
        self.load_sns_tone(part);
    }

    /// `part`'s cached SN Synth Tone, or `None` until every block of it has
    /// arrived (see [`load_sns_tone`](Self::load_sns_tone)).
    pub fn sns_tone(&self, part: u8) -> Option<SnSynthTone> {
        self.sns_tones.get(&part)?.blocks.tone()
    }

    /// The part's (bank MSB, bank LSB, PC).
    fn part_tone(&self, part: u8) -> (u8, u8, u8) {
        let p = &self.state.parts[part as usize];
        (p.tone_bank_msb, p.tone_bank_lsb, p.tone_pc)
    }

    /// Queue the RQ1 for `part`'s `block`, unless it is queued already.
    fn queue_sns_request(&mut self, part: u8, block: SnsBlock) {
        let key = sns_request_key(part, block);
        if self.queue.iter().any(|m| m.key == key) {
            return;
        }
        let bytes = sysex::build_rq1(self.device_id, &block.address(part), &block.size());
        self.queue.push(QueuedMessage {
            key,
            bytes,
            tracked: true,
            span: None,
        });
    }

    /// Drop `part`'s cached SN Synth Tone and its outstanding requests.
    fn invalidate_sns_tone(&mut self, part: u8) {
        if self.sns_tones.remove(&part).is_none() {
            return;
        }
        for block in SnsBlock::ALL {
            let key = sns_request_key(part, block);
            self.requests.cancel(&key);
            self.queue.retain(|m| m.key != key);
        }
    }

    /// Queue again the requests whose reply timed out, while retries remain.
    fn retry_requests(&mut self, now_ms: f64) {
        self.stale_replies
            .retain(|(_, _, sent_at)| now_ms - sent_at < REPLY_TIMEOUT_MS);
        for key in self.requests.expire_old(now_ms, REPLY_TIMEOUT_MS) {
            self.retry_sns_request(&key);
            self.retry_mixer_read(&key);
        }
    }

    /// Queue again the SN Synth block request of tracker key `key`, if it is
    /// one, while retries remain and the part's tone hasn't changed.
    fn retry_sns_request(&mut self, key: &str) {
        let Some((part, block)) = self.sns_tones.keys().find_map(|&part| {
            SnsBlock::ALL
                .into_iter()
                .find(|&block| sns_request_key(part, block) == key)
                .map(|block| (part, block))
        }) else {
            return;
        };
        let tone = self.part_tone(part);
        let Some(load) = self.sns_tones.get_mut(&part) else {
            return;
        };
        if load.tone != tone {
            self.invalidate_sns_tone(part);
            return;
        }
        let retries = &mut load.retries[block.index()];
        if load.blocks.has(block) || *retries >= MAX_RETRIES {
            return;
        }
        *retries += 1;
        self.queue_sns_request(part, block);
    }

    /// Store an SN Synth block reply in the cache of a part being read.
    /// Returns whether `address` and `data` were such a reply.
    fn handle_sns_block(&mut self, address: &Address, data: &[u8]) -> bool {
        let Some((part, block)) = self.sns_tones.keys().find_map(|&part| {
            (SnsBlock::ALL.into_iter())
                .find(|block| *address == block.address(part))
                .map(|block| (part, block))
        }) else {
            return false;
        };
        let key = sns_request_key(part, block);
        let data = self.keep_edits(&key, address, data);
        let load = self.sns_tones.get_mut(&part).expect("found above");
        if !load.blocks.store(block, &data) {
            return false;
        }
        self.requests.cancel(&key);
        true
    }

    /// `data`, the reply at `address` to the tracked read `key`, with the
    /// bytes written since that read left (sent or still queued) in place
    /// of the device's: the device answers in order, so those bytes hold
    /// the value from before the write, which the state already replaced.
    fn keep_edits(&self, key: &str, address: &Address, data: &[u8]) -> Vec<u8> {
        let span = dt1_span(address, data.len());
        let mut kept = data.to_vec();
        let mut put = |start: u32, bytes: &[u8]| {
            for (at, byte) in (start..).zip(bytes) {
                if span.contains(&at) {
                    kept[(at - span.start) as usize] = *byte;
                }
            }
        };
        // `drain` notes a sent read in both trackers at one `now_ms`.
        if let Some(sent_at) = self.requests.sent_at(key) {
            for (start, bytes) in self.sent_reads.written_since(&span, sent_at) {
                put(start, bytes);
            }
        }
        for m in self.queue.iter().filter(|m| m.span.is_some()) {
            if let Ok(dt1) = sysex::parse_dt1(&m.bytes) {
                put(dt1.address.value(), &dt1.data);
            }
        }
        kept
    }

    // -----------------------------------------------------------------------
    // Mixer load
    // -----------------------------------------------------------------------

    /// Start reading the whole mixer state from the device, dropping any
    /// read in progress.
    ///
    /// Replies update [`state`](Self::state) as they arrive, through
    /// [`handle_dt1`](Self::handle_dt1). Requests whose reply doesn't arrive
    /// within a timeout are sent again by [`drain`](Self::drain), a bounded
    /// number of times.
    pub fn load_mixer(&mut self) {
        for read in std::mem::take(&mut self.mixer_reads) {
            self.drop_mixer_read(&read.address);
        }
        self.mixer_failed.clear();
        self.queue_mixer_reads(MixerBlock::initial());
    }

    /// Whether a mixer load still waits for a block the mixer can't be shown
    /// without (see [`MixerBlock::is_primary`]).
    pub fn mixer_loading(&self) -> bool {
        self.mixer_reads.iter().any(|r| r.block.is_primary())
    }

    /// The mixer blocks whose read gave up after `MAX_RETRIES` tries, or
    /// that nothing could build a read for (the kit Comp+EQ block when the
    /// part dump naming it is missing). A fresh
    /// [`load_mixer`](Self::load_mixer) clears them.
    pub fn mixer_failed_blocks(&self) -> &[MixerBlock] {
        &self.mixer_failed
    }

    /// Queue the RQ1 of each block that has something to read.
    fn queue_mixer_reads(&mut self, blocks: impl IntoIterator<Item = MixerBlock>) {
        for block in blocks {
            let Some((address, size)) = block.request() else {
                // Only the kit Comp+EQ block has no read because its
                // prerequisite (the part dump naming the kit's bank) is
                // missing; the other unbuildable blocks (e.g. a GM2 tone's
                // name) simply have nothing to read on the device.
                if let MixerBlock::CompEq { .. } = block {
                    self.mixer_failed.push(block);
                }
                continue;
            };
            self.drop_mixer_read(&address);
            self.mixer_failed.retain(|b| *b != block);
            self.mixer_reads.push(MixerRead {
                block,
                address,
                retries: 0,
            });
            self.queue_mixer_request(&address, &size);
        }
    }

    /// Queue the RQ1 of the mixer read at `address`, unless it is queued
    /// already.
    fn queue_mixer_request(&mut self, address: &Address, size: &DataSize) {
        let key = mixer_request_key(address);
        if self.queue.iter().any(|m| m.key == key) {
            return;
        }
        let bytes = sysex::build_rq1(self.device_id, address, size);
        self.queue.push(QueuedMessage {
            key,
            bytes,
            tracked: true,
            span: None,
        });
    }

    /// Forget the mixer read at `address` and its outstanding request.
    fn drop_mixer_read(&mut self, address: &Address) {
        let size = (self.mixer_reads.iter())
            .find(|r| r.address == *address)
            .and_then(|r| r.block.request())
            .map(|(_, size)| size.value() as usize);
        self.mixer_reads.retain(|r| r.address != *address);
        let key = mixer_request_key(address);
        if let (Some(sent_at), Some(size)) = (self.requests.sent_at(&key), size) {
            self.stale_replies.push((*address, size, sent_at));
        }
        self.requests.cancel(&key);
        self.queue.retain(|m| m.key != key);
    }

    /// Whether the DT1 of `len` bytes at `address` is the late reply to a
    /// mixer read that
    /// was dropped (a tone change dropped the read of the old tone after its
    /// request had left). If so it is forgotten, and the caller should
    /// neither apply nor cache it: it describes a tone the Part no longer
    /// has. Call before [`handle_dt1`](Self::handle_dt1).
    pub fn take_stale_reply(&mut self, address: &Address, len: usize) -> bool {
        let Some(i) = (self.stale_replies.iter()).position(|(a, n, _)| a == address && *n == len)
        else {
            return false;
        };
        self.stale_replies.remove(i);
        true
    }

    /// The addresses of the DT1 reply of `len` bytes at `address` to take
    /// as the device's value now, in ascending order. The device answers in
    /// order, so a read sent before a write that overlaps it comes back with
    /// the value from before the write: those bytes are left out, and the
    /// caller should neither apply nor cache them. A reply that no read sent
    /// accounts for (a front-panel edit) is taken whole. Call once per
    /// incoming DT1, before [`handle_dt1`](Self::handle_dt1); `now_ms` is
    /// the clock of [`drain`](Self::drain). A read not answered within the
    /// reply timeout is forgotten.
    ///
    /// A write still queued is as much later than the reply as one sent
    /// after the read: the cache already holds it, so the bytes it covers
    /// are left out too.
    pub fn fresh_reply(&mut self, address: &Address, len: usize, now_ms: f64) -> Vec<Range<u32>> {
        let span = dt1_span(address, len);
        let mut fresh = self.sent_reads.reply(&span, now_ms, REPLY_TIMEOUT_MS);
        for queued in self.queue.iter().filter_map(|m| m.span.as_ref()) {
            fresh = (fresh.into_iter())
                .flat_map(|r| crate::read_tracker::minus(r, queued))
                .collect();
        }
        fresh
    }

    /// `data`, the reply at `address` to a tracked block read — one of a
    /// mixer load's [`MixerBlock`](crate::mixer_load::MixerBlock)s or an
    /// SN Synth tone's [`SnsBlock`](crate::sn_synth::SnsBlock)s — with the
    /// bytes written since that read left (sent or still queued) in place
    /// of the device's, or `None` if it answers no such read exactly (not
    /// at the block's address, or not its whole size).
    ///
    /// The device answers in order, so those bytes hold the value from
    /// before the write; [`handle_dt1`](Self::handle_dt1) keeps them over
    /// what the device said (see [`keep_edits`](Self::keep_edits)). A
    /// caller that once had to cut them out of the reply can take the
    /// block whole instead: cut to fit around them, the pieces match no
    /// block's address and size, and the read they answer would stay open
    /// until its retry.
    ///
    /// Call before [`fresh_reply`](Self::fresh_reply) takes the reply: the
    /// writes sent since the read left are only known while it is still
    /// tracked.
    pub fn tracked_block_reply(&self, address: &Address, data: &[u8]) -> Option<Vec<u8>> {
        let key = if (self.mixer_reads.iter()).any(|r| {
            r.address == *address
                && r.block
                    .request()
                    .is_some_and(|(_, size)| size.value() as usize == data.len())
        }) {
            mixer_request_key(address)
        } else {
            let (part, block) = (self.sns_tones.keys()).find_map(|&part| {
                (SnsBlock::ALL.into_iter())
                    .find(|block| {
                        *address == block.address(part)
                            && block.size().value() as usize == data.len()
                    })
                    .map(|block| (part, block))
            })?;
            sns_request_key(part, block)
        };
        Some(self.keep_edits(&key, address, data))
    }

    /// Queue again the mixer read of tracker key `key`, if it is one, while
    /// retries remain; else give it up.
    fn retry_mixer_read(&mut self, key: &str) {
        let Some(i) = (self.mixer_reads.iter()).position(|r| mixer_request_key(&r.address) == key)
        else {
            return;
        };
        let read = &mut self.mixer_reads[i];
        if read.retries >= MAX_RETRIES {
            let block = read.block;
            self.mixer_reads.remove(i);
            self.mixer_failed.push(block);
            return;
        }
        read.retries += 1;
        let (address, size) = read.block.request().expect("a queued read has a request");
        self.queue_mixer_request(&address, &size);
    }

    /// Apply a reply to a pending mixer read, queueing the reads it makes
    /// possible. Returns whether `address` and `data` were such a reply.
    fn handle_mixer_reply(&mut self, address: &Address, data: &[u8]) -> bool {
        let Some(i) = self.mixer_reads.iter().position(|r| {
            r.address == *address
                && r.block
                    .request()
                    .is_some_and(|(_, size)| size.value() as usize == data.len())
        }) else {
            return false;
        };
        let key = mixer_request_key(address);
        let data = self.keep_edits(&key, address, data);
        let read = self.mixer_reads.remove(i);
        self.requests.cancel(&key);
        let next = read.block.apply(&mut self.state, &data);
        self.queue_mixer_reads(next);
        true
    }

    // -----------------------------------------------------------------------
    // SN-A Tone Edit
    // -----------------------------------------------------------------------

    /// Set value `index` (0-based; 0 unless the field is the Modify
    /// Parameters) of an SN-A Common field for a part, sent nibblized when
    /// the field is.
    pub fn set_sna_common_param(
        &mut self,
        part: u8,
        field: SnaCommonField,
        index: u8,
        value: u16,
    ) -> Result<(), FieldIndexError<SnaCommonField>> {
        let position = field.element_position(index)?;
        let addr = crate::sn_acoustic::sna_common_param_address(part, position);
        self.send_dt1(&addr, &field.encode(value));
        // The Part's instrument, as the mixer load read it, follows the edit.
        let instrument = self
            .state
            .parts
            .get_mut(usize::from(part))
            .and_then(|p| p.sna_instrument.as_mut());
        if let Some(i) = instrument {
            match field {
                SnaCommonField::InstVariation => i.variation = value as u8,
                SnaCommonField::InstNumber => i.number = value as u8,
                _ => {}
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // SN-D Tone Edit
    // -----------------------------------------------------------------------

    /// Set an SN-D Common field for a part.
    pub fn set_snd_common_param(&mut self, part: u8, field: SndCommonField, value: u8) {
        let addr = crate::sn_drum::snd_common_param_address(part, field as u8);
        self.send_dt1(&addr, &field.encode(value.into()));
    }

    /// Set an SN-D Note field for a part and key, sent nibblized when the
    /// field is.
    pub fn set_snd_note_param(
        &mut self,
        part: u8,
        key: u8,
        field: SndNoteField,
        value: u16,
    ) -> Result<(), KeyOutOfRange> {
        let addr = crate::sn_drum::snd_note_param_address(part, key, field as u8)?;
        self.send_dt1(&addr, &field.encode(value));
        Ok(())
    }

    // -----------------------------------------------------------------------
    // PCM Synth Tone Edit
    // -----------------------------------------------------------------------

    /// Set value `index` (0-based; 0 unless the field holds one value per
    /// Matrix Control) of a PCM Synth Common field for a part.
    pub fn set_pcms_common_param(
        &mut self,
        part: u8,
        field: PcmsCommonField,
        index: u8,
        value: u8,
    ) -> Result<(), FieldIndexError<PcmsCommonField>> {
        let position = field.element_position(index)?;
        let addr = crate::pcm_synth::pcms_common_param_address(part, position);
        self.send_dt1(&addr, &field.encode(value.into()));
        Ok(())
    }

    /// Set value `index` (0-based; the Partial for the per-Partial fields,
    /// else 0) of a PCM Synth PMT field for a part.
    pub fn set_pcms_pmt_param(
        &mut self,
        part: u8,
        field: PcmsPmtField,
        index: u8,
        value: u8,
    ) -> Result<(), FieldIndexError<PcmsPmtField>> {
        let position = field.element_position(index)?;
        let addr = crate::pcm_synth::pcms_pmt_param_address(part, position);
        self.send_dt1(&addr, &field.encode(value.into()));
        Ok(())
    }

    /// Set value `index` (0-based; 0 unless the field is an envelope's
    /// times or levels, a control's switches or the LFO steps) of a PCM
    /// Synth Partial field for a part, sent nibblized when the field is.
    pub fn set_pcms_partial_param(
        &mut self,
        part: u8,
        partial: u8,
        field: PcmsPartialField,
        index: u8,
        value: u16,
    ) -> Result<(), FieldIndexError<PcmsPartialField>> {
        let position = field.element_position(index)?;
        let addr = crate::pcm_synth::pcms_partial_param_address(part, partial, position);
        self.send_dt1(&addr, &field.encode(value));
        Ok(())
    }

    // -----------------------------------------------------------------------
    // PCM Drum Kit Edit
    // -----------------------------------------------------------------------

    /// Set a part's PCM Drum Kit Level (0–127).
    pub fn set_pcmd_kit_level(&mut self, part: u8, value: u8) {
        let addr = crate::pcm_drum::pcmd_common_param_address(
            part,
            crate::pcm_drum::PcmdCommonField::KitLevel as u8,
        );
        self.send_dt1(&addr, &[value]);
    }

    /// Set value `wmt` (0-based WMT layer) of a WMT field in the Partial
    /// for `key`, sent nibblized when the field is.
    pub fn set_pcmd_wmt_param(
        &mut self,
        part: u8,
        key: u8,
        wmt: u8,
        field: crate::pcm_drum::PcmdWmtField,
        value: u16,
    ) -> Result<(), crate::pcm_drum::PcmdFieldError<crate::pcm_drum::PcmdWmtField>> {
        let position = field.element_position(wmt)?;
        let addr = crate::pcm_drum::pcmd_partial_param_address(part, key, position)?;
        self.send_dt1(&addr, &field.encode(value));
        Ok(())
    }

    /// Set element `index` (0-based; 0 unless the field is an envelope's
    /// times or levels) of a non-WMT field in the Partial for `key`.
    pub fn set_pcmd_partial_field(
        &mut self,
        part: u8,
        key: u8,
        field: crate::pcm_drum::PcmdPartialField,
        index: u8,
        value: u8,
    ) -> Result<(), crate::pcm_drum::PcmdFieldError<crate::pcm_drum::PcmdPartialField>> {
        let position = field.element_position(index)?;
        let addr = crate::pcm_drum::pcmd_partial_param_address(part, key, position)?;
        self.send_dt1(&addr, &[value]);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Drum Comp+EQ
    // -----------------------------------------------------------------------

    /// Set the Drum Comp+EQ global switch.
    pub fn set_drum_comp_eq_switch(&mut self, enabled: bool) {
        self.state.drum_comp_eq.enabled = enabled;
        self.send_dt1(&params::DRUM_COMP_EQ_SWITCH, &[u8::from(enabled)]);
    }

    /// Set the Drum Comp+EQ assigned part (0–15).
    pub fn set_drum_comp_eq_part(&mut self, part: u8) {
        self.state.drum_comp_eq.part = part;
        self.send_dt1(&params::DRUM_COMP_EQ_PART, &[part]);
    }

    /// Set a Comp+EQ unit output assign (0–12).
    pub fn set_drum_comp_eq_output_assign(&mut self, unit: u8, value: u8) {
        self.state.drum_comp_eq.output_assigns[unit as usize] = value;
        let addr = params::drum_comp_eq_output_assign(unit);
        self.send_dt1(&addr, &[value]);
    }

    /// The drum kit holding the Drum Comp+EQ units: the assigned part and
    /// its tone type (PCM Drum when its bank is not a known tone type).
    pub fn comp_eq_kit(&self) -> CompEqKit {
        let part = self.state.drum_comp_eq.part;
        let msb = self.state.parts[part as usize].tone_bank_msb;
        CompEqKit {
            part,
            tone_type: params::tone_type_from_bank_msb(msb).unwrap_or(ToneType::PcmDrum),
        }
    }

    /// The [`MixerScope`] of a scope kind and index: the part or Comp+EQ
    /// unit index, ignored for the other kinds. A Comp+EQ unit lives in
    /// the current [`comp_eq_kit`](Self::comp_eq_kit).
    pub fn mixer_scope(&self, kind: MixerScopeKind, index: u8) -> MixerScope {
        match kind {
            MixerScopeKind::Part => MixerScope::Part(index),
            MixerScopeKind::Ext => MixerScope::Ext,
            MixerScopeKind::Master => MixerScope::Master,
            MixerScopeKind::CompEqUnit => MixerScope::CompEqUnit {
                kit: self.comp_eq_kit(),
                unit: index,
            },
            MixerScopeKind::Common => MixerScope::Common,
        }
    }

    /// Set a mixer field in a scope: update the state and send it to the
    /// address core resolves for the scope ([`mixer_field_address`]).
    ///
    /// A switch or mute is on for any non-zero value.
    ///
    /// # Errors
    ///
    /// The [`MixerFieldError`] of [`mixer_field_address`]; nothing is
    /// changed or sent.
    pub fn set_mixer_field(
        &mut self,
        scope: MixerScope,
        field: MixerField,
        value: u8,
    ) -> Result<(), MixerFieldError> {
        let address = mixer_field_address(field, scope)?;
        let slot =
            mixer_slot(&mut self.state, scope, field).ok_or(MixerFieldError::NotInScope {
                field,
                scope: scope.kind(),
            })?;
        match slot {
            Slot::Byte(byte) => *byte = value,
            Slot::Flag(flag) => *flag = value != 0,
        }
        self.send_dt1(&address, &[value]);
        Ok(())
    }

    /// Set a Studio Set setting (a Tone Control source, the tempo, a MIDI
    /// channel's Phase Lock): update the state and send the field's DT1.
    ///
    /// # Errors
    ///
    /// [`StudioSetFieldError::ValueOutOfRange`] outside the field's range;
    /// nothing is changed or sent.
    pub fn set_studio_set_field(
        &mut self,
        field: StudioSetField,
        value: i32,
    ) -> Result<(), StudioSetFieldError> {
        let data = field.encode(value)?;
        field.store(&mut self.state.studio_set_settings, value);
        self.send_dt1(&field.address(), &data);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Part settings
    // -----------------------------------------------------------------------

    /// The raw value of `part`'s (0-based) `field`.
    ///
    /// # Panics
    /// If `part` is not below [`Self::NUM_PARTS`].
    pub fn part_setting(&self, part: u8, field: PartSetting) -> u8 {
        self.state.parts[usize::from(part)].settings.get(field)
    }

    /// Set `part`'s (0-based) `field` to `value`: update the state and send
    /// it. Returns the value stored, which a range's other end may hold
    /// back: a key or velocity Lower never goes above its Upper, nor an
    /// Upper below its Lower.
    ///
    /// The device answers neither of the Scale Tune writes that change
    /// other fields (`docs/midi/99-undocumented.md` §11): an offset makes
    /// the Type CUSTOM, which the state takes at once, and a Type or Key
    /// fills the offsets, which the Part's settings are read again for.
    ///
    /// # Errors
    ///
    /// [`PartSettingError::PartOutOfRange`] for a part past the device's,
    /// and [`PartSettingError::ValueOutOfRange`] for a value outside the
    /// field's range; nothing is changed or sent.
    pub fn set_part_setting(
        &mut self,
        part: u8,
        field: PartSetting,
        value: u8,
    ) -> Result<u8, PartSettingError> {
        let address = field.address(part)?;
        let spec = field.def().spec;
        if !(spec.min..=spec.max).contains(&i32::from(value)) {
            return Err(PartSettingError::ValueOutOfRange {
                field,
                value,
                min: spec.min,
                max: spec.max,
            });
        }
        let settings = &mut self.state.parts[usize::from(part)].settings;
        let value = settings.constrain(field, value);
        settings.set(field, value);
        if field.is_scale_tune_offset() {
            settings.set(PartSetting::ScaleTuneType, part_settings::SCALE_TUNE_CUSTOM);
        }
        self.send_dt1(&address, &field.encode(value));
        if matches!(
            field,
            PartSetting::ScaleTuneType | PartSetting::ScaleTuneKey
        ) {
            self.queue_mixer_reads([MixerBlock::PartSettings(part)]);
        }
        Ok(value)
    }

    // -----------------------------------------------------------------------
    // Preview
    // -----------------------------------------------------------------------

    /// Start phrase preview on the given part (1–16).
    ///
    /// Sends the undocumented DT1 at `0F 00 20 00` that simulates pressing
    /// the hardware VOLUME knob. If preview is already active on another
    /// part, sends OFF first.
    pub fn preview_start(&mut self, part: u8) {
        assert!(
            (1..=Self::NUM_PARTS).contains(&part),
            "part must be 1–{}",
            Self::NUM_PARTS
        );
        if self.state.preview_part != 0 {
            self.preview_stop();
        }
        self.state.preview_part = part;
        let addr = Address::new(0x0F, 0x00, 0x20, 0x00);
        let bytes = sysex::build_dt1(self.device_id, &addr, &[part]);
        // Use send_raw with a unique key to avoid coalescing with stop.
        self.send_raw("preview:start", bytes);
    }

    /// Stop any active phrase preview.
    pub fn preview_stop(&mut self) {
        self.state.preview_part = 0;
        let addr = Address::new(0x0F, 0x00, 0x20, 0x00);
        let bytes = sysex::build_dt1(self.device_id, &addr, &[0x00]);
        self.send_raw("preview:stop", bytes);
    }

    /// Toggle phrase preview for the given part (1–16).
    ///
    /// If the same part is already previewing, stops it. Otherwise starts
    /// preview on the new part.
    pub fn preview_toggle(&mut self, part: u8) {
        if self.state.preview_part == part {
            self.preview_stop();
        } else {
            self.preview_start(part);
        }
    }
}

/// The name as the device will report it: the encoded bytes, trailing
/// padding trimmed.
fn stored_name(encoded: &[u8]) -> String {
    String::from_utf8_lossy(encoded).trim_end().to_string()
}

#[cfg(test)]
mod tests {
    #[test]
    fn mixer_fx_value_reads_each_fx_field_from_its_block_state() {
        use super::*;
        use crate::param_registry::mixer_param;
        let fx = FxState {
            enabled: true,
            fx_type: 2,
            level: 90,
            output: 3,
            output_assign: 1,
            params: Vec::new(),
        };
        assert_eq!(mixer_fx_value(MixerField::ChorusSwitch, &fx), Some(1));
        assert_eq!(mixer_fx_value(MixerField::ReverbType, &fx), Some(2));
        assert_eq!(mixer_fx_value(MixerField::ChorusLevel, &fx), Some(90));
        assert_eq!(mixer_fx_value(MixerField::ChorusOutputAssign, &fx), Some(1));
        assert_eq!(mixer_fx_value(MixerField::ChorusOutputSelect, &fx), Some(3));
        assert_eq!(mixer_fx_value(MixerField::ReverbOutputAssign, &fx), Some(3));
        assert_eq!(mixer_fx_value(MixerField::PartLevel, &fx), None);
        // Every field with an FX role reads; no other does.
        for field in MixerField::ALL {
            let def = mixer_param(field);
            assert_eq!(
                mixer_fx_value(field, &fx).is_some(),
                def.fx_role.is_some(),
                "{field:?}"
            );
        }
    }

    #[test]
    fn the_coalescing_rule_replaces_covered_passes_unrelated_and_stops_at_overlaps() {
        let new = 10..14;
        assert_eq!(coalesce(&new, Some(&(11..12))), Coalesce::Replace);
        assert_eq!(coalesce(&new, Some(&(20..21))), Coalesce::PassOver);
        assert_eq!(coalesce(&new, Some(&(12..16))), Coalesce::Stop);
        assert_eq!(coalesce(&new, None), Coalesce::Stop);
        // A select is never passed over.
        let select = params::part_address(0, part::TONE_BANK_MSB).value();
        assert_eq!(
            coalesce(&(select..select + 1), Some(&(20..21))),
            Coalesce::Stop
        );
    }

    #[test]
    fn write_dt1_takes_every_write_in_the_echo_window_and_never_a_reply() {
        let mut device = DeviceState::new(0x10);
        let level = params::part_address(2, part::LEVEL);
        for (now, value) in [(0.0, 100), (10.0, 50), (20.0, 70)] {
            device.write_dt1(&level, &[value]);
            device.drain(now);
            assert_eq!(device.state().parts[2].level, value);
        }
    }

    #[test]
    fn write_dt1_to_a_tone_select_changes_the_tone_and_a_partial_one_keeps_the_rest() {
        let mut device = DeviceState::new(0x10);
        let select = params::part_address(4, part::TONE_BANK_MSB);
        let done = device.write_dt1(&select, &[95, 0, 7]);
        assert_eq!(
            done,
            LocalWrite {
                tones: vec![4],
                studio_set: false
            }
        );
        let part = &device.state().parts[4];
        assert_eq!(
            (part.tone_bank_msb, part.tone_bank_lsb, part.tone_pc),
            (95, 0, 7)
        );
        // Only the program number: the bank stays.
        let pc = params::part_address(4, part::TONE_PC);
        device.write_dt1(&pc, &[9]);
        let part = &device.state().parts[4];
        assert_eq!(
            (part.tone_bank_msb, part.tone_bank_lsb, part.tone_pc),
            (95, 0, 9)
        );
    }

    #[test]
    fn write_dt1_to_the_studio_set_select_switches_the_set() {
        let mut device = DeviceState::new(0x10);
        let done = device.write_dt1(&params::SETUP_STUDIO_SET_BS_MSB, &[85, 0, 12]);
        assert!(done.studio_set && done.tones.is_empty());
        assert_eq!(device.state().studio_set_pc, 12);
    }

    #[test]
    fn write_dt1_splits_a_block_around_the_select_and_caches_the_data() {
        let mut device = DeviceState::new(0x10);
        // Part 2's block from its Receive Channel through its Pan.
        let start = params::part_address(1, part::RECEIVE_CHANNEL);
        let mut data = vec![0u8; 0x0B];
        data[0x06] = 89; // bank MSB
        data[0x09] = 33; // level
        let done = device.write_dt1(&start, &data);
        assert_eq!(done.tones, vec![1]);
        assert_eq!(device.state().parts[1].level, 33);
        assert_eq!(device.state().parts[1].tone_bank_msb, 89);
    }

    use super::*;
    use crate::expansions;
    use crate::sn_synth;

    #[test]
    fn set_mixer_field_writes_part_and_ext_surround() {
        let mut dev = DeviceState::new(0x10);
        let part = dev.mixer_scope(MixerScopeKind::Part, 3);
        dev.set_mixer_field(part, MixerField::SurroundWidth, 20)
            .unwrap();
        assert_eq!(dev.state().surround.parts[3].width, 20);
        let expected = sysex::build_dt1(
            0x10,
            &params::part_address(3, params::part_surround::WIDTH),
            &[20],
        );
        assert_eq!(dev.drain(0.0), Some(expected));

        let ext = dev.mixer_scope(MixerScopeKind::Ext, 0);
        dev.set_mixer_field(ext, MixerField::SurroundLr, 10)
            .unwrap();
        assert_eq!(dev.state().surround.ext.lr, 10);
        let common = dev.mixer_scope(MixerScopeKind::Common, 0);
        dev.set_mixer_field(common, MixerField::SurroundSwitch, 1)
            .unwrap();
        assert!(dev.state().surround.enabled);
    }

    #[test]
    fn set_mixer_field_writes_the_ext_sends() {
        let mut dev = DeviceState::new(0x10);
        let ext = dev.mixer_scope(MixerScopeKind::Ext, 0);
        dev.set_mixer_field(ext, MixerField::ExtChorusSend, 40)
            .unwrap();
        dev.set_mixer_field(ext, MixerField::ExtReverbSend, 50)
            .unwrap();
        let s = dev.state();
        assert_eq!((s.ext_chorus_send, s.ext_reverb_send), (40, 50));
        let chorus = sysex::build_dt1(0x10, &params::EXT_PART_CHORUS_SEND, &[40]);
        let reverb = sysex::build_dt1(0x10, &params::EXT_PART_REVERB_SEND, &[50]);
        assert_eq!(dev.drain(0.0), Some(chorus));
        assert_eq!(dev.drain(1000.0), Some(reverb));
    }

    #[test]
    fn set_mixer_field_writes_part_eq() {
        let mut dev = DeviceState::new(0x10);
        let scope = dev.mixer_scope(MixerScopeKind::Part, 4);
        dev.set_mixer_field(scope, MixerField::EqMidGain, 20)
            .unwrap();
        assert_eq!(dev.state().parts[4].eq.mid_gain, 20);
        let expected = sysex::build_dt1(
            0x10,
            &params::part_eq_address(4, params::part_eq::MID_GAIN),
            &[20],
        );
        assert_eq!(dev.drain(0.0), Some(expected));
    }

    #[test]
    fn set_mixer_field_writes_the_strip_fields_outside_their_blocks() {
        let mut dev = DeviceState::new(0x10);
        let part = dev.mixer_scope(MixerScopeKind::Part, 5);
        dev.set_mixer_field(part, MixerField::SurroundAmbienceSend, 90)
            .unwrap();
        assert_eq!(dev.state().surround.parts[5].ambience_send, 90);
        let unit = dev.mixer_scope(MixerScopeKind::CompEqUnit, 2);
        dev.set_mixer_field(unit, MixerField::CompOutputAssign, 7)
            .unwrap();
        assert_eq!(dev.state().drum_comp_eq.output_assigns[2], 7);
        dev.set_mixer_field(MixerScope::Common, MixerField::DrumCompEqSwitch, 1)
            .unwrap();
        assert!(dev.state().drum_comp_eq.enabled);
    }

    #[test]
    fn set_mixer_field_switches_master_eq() {
        let mut dev = DeviceState::new(0x10);
        dev.set_mixer_field(MixerScope::Master, MixerField::EqSwitch, 0)
            .unwrap();
        assert!(!dev.state().master_eq.enabled);
        let expected = sysex::build_dt1(0x10, &params::MASTER_EQ_SWITCH, &[0]);
        assert_eq!(dev.drain(0.0), Some(expected));
    }

    #[test]
    fn set_mixer_field_writes_the_assigned_kits_comp_eq_unit() {
        let mut dev = DeviceState::new(0x10);
        dev.state_mut().drum_comp_eq.part = 9;
        dev.state_mut().parts[9].tone_bank_msb = 88; // SN Drum
        let scope = dev.mixer_scope(MixerScopeKind::CompEqUnit, 3);
        let kit = CompEqKit {
            part: 9,
            tone_type: ToneType::SnDrum,
        };
        assert_eq!(scope, MixerScope::CompEqUnit { kit, unit: 3 });
        dev.set_mixer_field(scope, MixerField::EqHighFreq, 2)
            .unwrap();
        assert_eq!(dev.state().drum_comp_eq.units[3].eq_high_freq, 2);
        let expected = sysex::build_dt1(
            0x10,
            &params::comp_eq_param_address(9, ToneType::SnDrum, 3, params::comp_eq::EQ_HIGH_FREQ),
            &[2],
        );
        assert_eq!(dev.drain(0.0), Some(expected));
    }

    #[test]
    fn set_mixer_field_rejects_a_field_outside_its_scope() {
        let mut dev = DeviceState::new(0x10);
        assert_eq!(
            dev.set_mixer_field(MixerScope::Ext, MixerField::EqLowGain, 3),
            Err(MixerFieldError::NotInScope {
                field: MixerField::EqLowGain,
                scope: MixerScopeKind::Ext,
            })
        );
        assert!(!dev.has_pending());
    }

    #[test]
    fn typed_setters_agree_with_mixer_field_addresses() {
        type Set = fn(&mut DeviceState);
        let unit = DeviceState::new(0x10).mixer_scope(MixerScopeKind::CompEqUnit, 4);
        let cases: [(Set, MixerScope, MixerField); 16] = [
            (
                |d| d.set_part_level(2, 1),
                MixerScope::Part(2),
                MixerField::PartLevel,
            ),
            (
                |d| d.set_part_pan(2, 1),
                MixerScope::Part(2),
                MixerField::PartPan,
            ),
            (
                |d| d.set_part_mute(2, true),
                MixerScope::Part(2),
                MixerField::PartMute,
            ),
            (
                |d| d.set_part_chorus_send(2, 1),
                MixerScope::Part(2),
                MixerField::PartChorusSend,
            ),
            (
                |d| d.set_part_reverb_send(2, 1),
                MixerScope::Part(2),
                MixerField::PartReverbSend,
            ),
            (
                |d| d.set_part_receive_channel(2, 1),
                MixerScope::Part(2),
                MixerField::PartReceiveChannel,
            ),
            (
                |d| d.set_part_output_assign(2, 1),
                MixerScope::Part(2),
                MixerField::PartOutputAssign,
            ),
            (
                |d| d.set_master_level(1),
                MixerScope::Master,
                MixerField::MasterLevel,
            ),
            (
                |d| d.set_ext_level(1),
                MixerScope::Ext,
                MixerField::ExtLevel,
            ),
            (
                |d| d.toggle_ext_mute(),
                MixerScope::Ext,
                MixerField::ExtMute,
            ),
            (
                |d| d.toggle_chorus_switch(),
                MixerScope::Common,
                MixerField::ChorusSwitch,
            ),
            (
                |d| d.set_reverb_param(params::reverb::LEVEL, 1),
                MixerScope::Common,
                MixerField::ReverbLevel,
            ),
            (
                |d| d.set_solo_part(1),
                MixerScope::Common,
                MixerField::SoloPart,
            ),
            (
                |d| d.set_drum_comp_eq_part(3),
                MixerScope::Common,
                MixerField::DrumCompEqPart,
            ),
            (
                |d| d.set_drum_comp_eq_switch(true),
                MixerScope::Common,
                MixerField::DrumCompEqSwitch,
            ),
            (
                |d| d.set_drum_comp_eq_output_assign(4, 1),
                unit,
                MixerField::CompOutputAssign,
            ),
        ];
        for (set, scope, field) in cases {
            let mut typed = DeviceState::new(0x10);
            set(&mut typed);
            let sent = typed.drain(0.0).unwrap();
            let address = mixer_field_address(field, scope).unwrap();
            // F0 41 <dev> 00 00 64 12, then the 4 address bytes.
            assert_eq!(&sent[7..11], address.as_bytes(), "{field:?}");
        }
    }

    #[test]
    fn every_scoped_mixer_field_has_a_state_slot() {
        let kinds = [
            MixerScopeKind::Part,
            MixerScopeKind::Ext,
            MixerScopeKind::Master,
            MixerScopeKind::CompEqUnit,
            MixerScopeKind::Common,
        ];
        let mut dev = DeviceState::new(0x10);
        for kind in kinds {
            let scope = dev.mixer_scope(kind, 1);
            for field in MixerField::ALL {
                assert_eq!(
                    mixer_slot(&mut dev.state, scope, field).is_some(),
                    field.in_scope(kind),
                    "{field:?} in {kind:?}"
                );
            }
        }
    }

    #[test]
    fn chorus_output_assign_writes_its_own_offset() {
        let mut dev = DeviceState::new(0x10);
        dev.set_chorus_param(params::chorus::OUTPUT_ASSIGN, 3);
        assert_eq!(dev.state().chorus.output_assign, 3);
        let expected = sysex::build_dt1(
            0x10,
            &params::chorus_address(params::chorus::OUTPUT_ASSIGN),
            &[3],
        );
        assert_eq!(dev.drain(0.0), Some(expected));
    }

    #[test]
    fn chorus_output_select_writes_its_own_offset() {
        let mut dev = DeviceState::new(0x10);
        dev.set_chorus_param(params::chorus::OUTPUT_SELECT, 2);
        assert_eq!(dev.state().chorus.output, 2);
        let expected = sysex::build_dt1(
            0x10,
            &params::chorus_address(params::chorus::OUTPUT_SELECT),
            &[2],
        );
        assert_eq!(dev.drain(0.0), Some(expected));
        // The output assign at 0x02 is independent of the select.
        dev.set_chorus_param(params::chorus::OUTPUT_ASSIGN, 1);
        assert_eq!(dev.state().chorus.output, 2);
        assert_eq!(dev.state().chorus.output_assign, 1);
        assert!(dev.has_pending());
    }

    #[test]
    fn expansion_slots_start_unknown_and_follow_reads() {
        let srx03 = expansions::by_name("SRX-03").unwrap();
        let mut dev = DeviceState::new(0x10);
        assert_eq!(dev.expansion_slots(), None);
        assert_eq!(dev.is_loaded(srx03), None);

        let slots = ExpansionSlots::from_values(&[0x03, 0x05, 0x07, 0x08]).unwrap();
        dev.set_expansion_slots(slots);
        assert_eq!(dev.expansion_slots(), Some(&slots));
        assert_eq!(dev.is_loaded(srx03), Some(true));
        assert_eq!(
            dev.is_loaded(expansions::by_name("ExPCM").unwrap()),
            Some(false)
        );

        dev.expansion_slots_timed_out();
        assert_eq!(dev.is_loaded(srx03), None);

        assert_eq!(
            dev.build_expansion_slots_request(),
            expansion_slots::build_read_request(0x10)
        );
        let read = expansion_slots::SLOT_READ_ADDR;
        assert!(dev.handle_expansion_dt1(&read, &[0x03, 0x05, 0x07, 0x08], 0.0));
        assert_eq!(dev.expansion_slots(), Some(&slots));
        assert!(dev.handle_expansion_dt1(&read, &[0x7F, 0, 0, 0], 0.0));
        assert_eq!(dev.expansion_slots(), None);
    }

    #[test]
    fn expansion_load_holds_the_queue_until_done() {
        let mut dev = DeviceState::new(0x10);
        let target = ExpansionSlots::from_values(&[0x01, 0x05, 0x07, 0x08]).unwrap();
        assert_eq!(
            dev.start_expansion_load(target),
            Err(LoadError::SlotsUnknown)
        );

        let current = ExpansionSlots::from_values(&[0x03, 0x05, 0x07, 0x08]).unwrap();
        dev.set_expansion_slots(current);
        dev.start_expansion_load(target).unwrap();
        assert_eq!(dev.start_expansion_load(target), Err(LoadError::Busy));
        dev.set_part_level(0, 100);

        assert!(matches!(
            dev.next_load_action(0.0),
            Some(LoadAction::Send(_))
        ));
        assert_eq!(dev.drain(1_000.0), None, "queue held during the load");
        let started = Address::new(0x0F, 0x00, 0x30, 0x01);
        assert!(dev.handle_expansion_dt1(&started, &[0; 4], 70.0));
        assert!(matches!(
            dev.next_load_action(570.0),
            Some(LoadAction::Poll(_))
        ));
        let read = expansion_slots::SLOT_READ_ADDR;
        assert!(dev.handle_expansion_dt1(&read, &target.values(), 5_000.0));
        assert_eq!(
            dev.next_load_action(5_000.0),
            Some(LoadAction::Done(LoadOutcome::Loaded(target)))
        );
        assert_eq!(dev.expansion_slots(), Some(&target));
        assert_eq!(dev.next_load_action(5_000.0), None);
        assert!(dev.drain(5_000.0).is_some(), "queue released");
    }

    #[test]
    fn expansion_load_sends_respect_the_throttle() {
        let mut dev = DeviceState::new(0x10);
        let current = ExpansionSlots::from_values(&[0x03, 0x05, 0x07, 0x08]).unwrap();
        dev.set_expansion_slots(current);
        dev.set_part_level(0, 100);
        assert!(dev.drain(1_000.0).is_some());
        dev.start_expansion_load(current.with(0, None)).unwrap();
        assert_eq!(
            dev.next_load_action(1_010.0),
            Some(LoadAction::Wait(THROTTLE_MS - 10.0))
        );
        assert!(matches!(
            dev.next_load_action(1_000.0 + THROTTLE_MS),
            Some(LoadAction::Send(_))
        ));
    }

    #[test]
    fn plan_expansion_load_uses_part_banks() {
        let mut dev = DeviceState::new(0x10);
        let current = ExpansionSlots::from_values(&[0x03, 0x05, 0x07, 0x08]).unwrap();
        let target = current.with(0, None);
        assert_eq!(
            dev.plan_expansion_load(&target),
            Err(LoadError::SlotsUnknown)
        );
        dev.set_expansion_slots(current);
        // Part 2 on SRX-03 (MSB 93, LSB 2), which the load unloads.
        dev.state_mut().parts[1].tone_bank_msb = 93;
        dev.state_mut().parts[1].tone_bank_lsb = 2;
        let plan = dev.plan_expansion_load(&target).unwrap();
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.silenced_parts, [2]);
    }

    #[test]
    fn parts_using_expansion_follows_part_tones() {
        let mut dev = DeviceState::new(0x10);
        let srx03 = expansions::by_name("SRX-03").unwrap();
        assert!(dev.parts_using_expansion(srx03).is_empty());
        for part in [1, 5] {
            dev.state_mut().parts[part].tone_bank_msb = 93;
            dev.state_mut().parts[part].tone_bank_lsb = 2;
        }
        assert_eq!(dev.parts_using_expansion(srx03), [2, 6]);
    }

    #[test]
    fn preselect_expansion_slot_skips_slots_parts_use() {
        let mut dev = DeviceState::new(0x10);
        let slots = ExpansionSlots::from_values(&[0x03, 0x05, 0x07, 0x08]).unwrap();
        assert_eq!(dev.preselect_expansion_slot(&slots), 0);
        // Part 1 on SRX-03 (MSB 93, LSB 2), in slot A.
        dev.state_mut().parts[0].tone_bank_msb = 93;
        dev.state_mut().parts[0].tone_bank_lsb = 2;
        assert_eq!(dev.preselect_expansion_slot(&slots), 1);
        assert_eq!(dev.preselect_expansion_slot(&slots.with(3, None)), 3);
    }

    #[test]
    fn expansion_load_timeout_leaves_slots_unknown() {
        let mut dev = DeviceState::new(0x10);
        let current = ExpansionSlots::from_values(&[0x03, 0x05, 0x07, 0x08]).unwrap();
        dev.set_expansion_slots(current);
        dev.start_expansion_load(current.with(0, None)).unwrap();
        dev.next_load_action(0.0);
        assert_eq!(
            dev.next_load_action(60_000.0),
            Some(LoadAction::Done(LoadOutcome::TimedOut))
        );
        assert_eq!(dev.expansion_slots(), None);
    }

    #[test]
    fn send_dt1_coalesces_same_address() {
        let mut dev = DeviceState::new(0x10);
        dev.set_part_level(0, 50);
        dev.set_part_level(0, 80);
        // Should have coalesced to one message.
        assert_eq!(dev.queue.len(), 1);
    }

    #[test]
    fn recorded_writes_are_each_edit_before_coalescing_and_only_while_on() {
        let mut dev = DeviceState::new(0x10);
        dev.set_part_level(0, 50);
        assert!(dev.take_writes().is_empty(), "off by default");

        dev.record_writes(true);
        dev.set_part_level(0, 60);
        dev.set_part_level(0, 80);
        dev.set_part_pan(1, 10);
        let writes = dev.take_writes();
        // The queue coalesced the two levels; the log kept both edits.
        assert_eq!(
            writes,
            [
                QueuedWrite {
                    address: params::part_address(0, part::LEVEL),
                    data: vec![60]
                },
                QueuedWrite {
                    address: params::part_address(0, part::LEVEL),
                    data: vec![80]
                },
                QueuedWrite {
                    address: params::part_address(1, part::PAN),
                    data: vec![10]
                },
            ]
        );
        assert!(dev.take_writes().is_empty(), "taken once");

        dev.record_writes(false);
        dev.set_part_level(0, 90);
        assert!(dev.take_writes().is_empty());
    }

    #[test]
    fn a_parts_mfx_type_is_remembered_from_what_is_written_or_read_until_its_tone_changes() {
        use crate::mfx::MfxHeaderField;
        let mut dev = DeviceState::new(0x10);
        assert_eq!(dev.mfx_type(2), None);
        dev.set_mfx_type(2, ToneType::SnSynth, 34).unwrap();
        assert_eq!(dev.mfx_type(2), Some(34));
        assert_eq!(dev.mfx_type(3), None, "per Part");
        dev.set_mfx_header_param(2, ToneType::SnSynth, MfxHeaderField::Type, 0, 5)
            .unwrap();
        assert_eq!(dev.mfx_type(2), Some(5));
        // Another header field is not the type.
        dev.set_mfx_header_param(2, ToneType::SnSynth, MfxHeaderField::ChorusSend, 0, 9)
            .unwrap();
        assert_eq!(dev.mfx_type(2), Some(5));
        dev.note_mfx_type(3, 7);
        assert_eq!(dev.mfx_type(3), Some(7));
        dev.change_part_tone(2, 89, 0, 1);
        assert_eq!(dev.mfx_type(2), None, "a new tone has its own MFX");
        assert_eq!(dev.mfx_type(3), Some(7));
        // An unknown type is not remembered.
        assert!(dev.set_mfx_type(4, ToneType::SnSynth, 200).is_none());
        assert_eq!(dev.mfx_type(4), None);
    }

    #[test]
    fn has_writes_says_whether_the_log_holds_any() {
        let mut dev = DeviceState::new(0x10);
        assert!(!dev.has_writes());
        dev.record_writes(true);
        assert!(!dev.has_writes());
        dev.set_part_level(0, 70);
        assert!(dev.has_writes());
        dev.take_writes();
        assert!(!dev.has_writes());
    }

    #[test]
    fn the_write_log_keeps_the_newest_up_to_its_limit() {
        let mut dev = DeviceState::new(0x10);
        dev.record_writes(true);
        for value in 0..=127u8 {
            for _ in 0..=(WRITE_LOG_LIMIT / 128) {
                dev.set_part_level(0, value);
            }
        }
        let writes = dev.take_writes();
        assert_eq!(writes.len(), WRITE_LOG_LIMIT);
        assert_eq!(writes.last().map(|w| w.data.clone()), Some(vec![127]));
    }

    /// The DT1s drained, in order, as (address bytes, data).
    fn drain_dt1s(dev: &mut DeviceState) -> Vec<(Address, Vec<u8>)> {
        let mut out = Vec::new();
        let mut now = 0.0;
        while let Some(msg) = dev.drain(now) {
            if let Ok(dt1) = sysex::parse_dt1(&msg) {
                out.push((dt1.address, dt1.data));
            }
            now += 100.0;
        }
        out
    }

    /// The value the device holds at `at` after the DT1s, if written.
    fn final_byte(dt1s: &[(Address, Vec<u8>)], at: &Address) -> Option<u8> {
        let mut value = None;
        for (addr, data) in dt1s {
            let start = addr.value();
            let target = at.value();
            if (start..start + data.len() as u32).contains(&target) {
                value = Some(data[(target - start) as usize]);
            }
        }
        value
    }

    #[test]
    fn dt1_inside_queued_block_does_not_replace_it() {
        let x = params::part_address(0, part::PAN);
        let mut dev = DeviceState::new(0x10);
        dev.send_dt1(&x, &[1, 2, 3, 4]);
        dev.send_dt1(&x, &[9]);
        let sent = drain_dt1s(&mut dev);
        for (i, want) in [9, 2, 3, 4].into_iter().enumerate() {
            assert_eq!(final_byte(&sent, &x.offset([0, 0, 0, i as u8])), Some(want));
        }
    }

    #[test]
    fn newer_block_wins_over_write_inside_older_block() {
        let x = params::part_address(0, part::PAN);
        let mut dev = DeviceState::new(0x10);
        dev.send_dt1(&x, &[1, 2, 3, 4]);
        dev.send_dt1(&x.offset([0, 0, 0, 2]), &[9]);
        dev.send_dt1(&x, &[5, 6, 7, 8]);
        let sent = drain_dt1s(&mut dev);
        for (i, want) in [5, 6, 7, 8].into_iter().enumerate() {
            assert_eq!(final_byte(&sent, &x.offset([0, 0, 0, i as u8])), Some(want));
        }
    }

    #[test]
    fn covering_write_replaces_several_queued_dt1s() {
        let x = params::part_address(0, part::PAN);
        let mut dev = DeviceState::new(0x10);
        dev.send_dt1(&x, &[1]);
        dev.send_dt1(&x.offset([0, 0, 0, 1]), &[2]);
        dev.send_dt1(&x, &[5, 6]);
        assert_eq!(dev.queue.len(), 1);
        assert_eq!(drain_dt1s(&mut dev), vec![(x, vec![5, 6])]);
    }

    #[test]
    fn write_does_not_move_ahead_of_a_part_tone_select() {
        let level = params::part_address(0, part::LEVEL);
        let mut dev = DeviceState::new(0x10);
        dev.send_dt1(&level, &[10]);
        dev.change_part_tone(0, 1, 2, 3);
        dev.send_dt1(&level, &[20]);
        let sent = drain_dt1s(&mut dev);
        let select = sent
            .iter()
            .position(|(a, _)| *a == params::part_address(0, part::TONE_BANK_MSB))
            .expect("select drained");
        let last = sent.iter().rposition(|(a, _)| *a == level).unwrap();
        assert!(last > select);
        assert_eq!(final_byte(&sent, &level), Some(20));
    }

    #[test]
    fn write_does_not_move_ahead_of_a_studio_set_select() {
        let level = params::part_address(0, part::LEVEL);
        let mut dev = DeviceState::new(0x10);
        dev.send_dt1(&level, &[10]);
        dev.send_dt1(&params::SETUP_STUDIO_SET_PC, &[3]);
        dev.send_dt1(&level, &[20]);
        let sent = drain_dt1s(&mut dev);
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[2], (level, vec![20]));
    }

    #[test]
    fn split_write_loses_no_chunk_to_a_write_at_a_chunk_start() {
        let x = params::part_address(0, part::PAN);
        let data: Vec<u8> = (0..300).map(|i| (i % 100) as u8).collect();
        let mut dev = DeviceState::new(0x10);
        dev.send_dt1(&x, &data);
        let second = CHUNK;
        let at = DataSize::from_value(second as u32).unwrap();
        dev.send_dt1(&x.offset(*at.as_bytes()), &[127]);
        let sent = drain_dt1s(&mut dev);
        for (i, want) in data.iter().enumerate() {
            let want = if i == second { 127 } else { *want };
            let off = DataSize::from_value(i as u32).unwrap();
            assert_eq!(final_byte(&sent, &x.offset(*off.as_bytes())), Some(want));
        }
    }

    #[test]
    fn a_raw_message_between_two_writes_keeps_them_apart() {
        let level = params::part_address(0, part::LEVEL);
        let mut dev = DeviceState::new(0x10);
        dev.send_dt1(&level, &[10]);
        dev.send_raw("store", vec![0xF0, 0x41, 0xF7]);
        dev.send_dt1(&level, &[20]);
        assert_eq!(dev.queue.len(), 3);
        assert_eq!(dev.queue[2].key, format!("dt1:{level}"));
        assert_eq!(dev.queue[1].key, "store");
    }

    #[test]
    fn a_select_does_not_jump_over_a_write_queued_after_a_select() {
        let msb = params::part_address(0, part::TONE_BANK_MSB);
        let tone_write = Address::new(0x19, 0x00, 0x00, 0x10);
        let mut dev = DeviceState::new(0x10);
        dev.send_dt1(&msb, &[1, 2, 3]);
        dev.send_dt1(&tone_write, &[7]);
        dev.send_dt1(&msb, &[4, 5, 6]);
        let sent = drain_dt1s(&mut dev);
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[2], (msb, vec![4, 5, 6]));
    }

    #[test]
    fn tone_select_fields_are_contiguous() {
        for part in 0..DeviceState::NUM_PARTS {
            let msb = params::part_address(part, part::TONE_BANK_MSB);
            assert_eq!(
                params::part_address(part, part::TONE_BANK_LSB),
                msb.offset([0, 0, 0, 1])
            );
            assert_eq!(
                params::part_address(part, part::TONE_PC),
                msb.offset([0, 0, 0, 2])
            );
        }
        let msb = params::SETUP_STUDIO_SET_BS_MSB;
        assert_eq!(params::SETUP_STUDIO_SET_BS_LSB, msb.offset([0, 0, 0, 1]));
        assert_eq!(params::SETUP_STUDIO_SET_PC, msb.offset([0, 0, 0, 2]));
    }

    #[test]
    fn touches_select_matches_each_part_and_the_studio_set() {
        for part in 0..DeviceState::NUM_PARTS {
            for off in [part::TONE_BANK_MSB, part::TONE_BANK_LSB, part::TONE_PC] {
                let v = params::part_address(part, off).value();
                assert!(touches_select(&(v..v + 1)));
            }
            let level = params::part_address(part, part::LEVEL).value();
            assert!(!touches_select(&(level..level + 1)));
        }
        let v = params::SETUP_STUDIO_SET_PC.value();
        assert!(touches_select(&(v..v + 1)));
    }

    #[test]
    fn ten_tone_changes_drain_as_one_select() {
        let mut dev = DeviceState::new(0x10);
        for pc in 0..10 {
            dev.change_part_tone(0, 89, 64, pc);
        }
        let msb = params::part_address(0, part::TONE_BANK_MSB);
        let selects: Vec<_> = drain_dt1s(&mut dev)
            .into_iter()
            .filter(|(a, _)| *a == msb)
            .collect();
        assert_eq!(selects, vec![(msb, vec![89, 64, 9])]);
    }

    #[test]
    fn ten_studio_set_switches_drain_as_one_select() {
        let mut dev = DeviceState::new(0x10);
        for pc in 0..10 {
            dev.switch_studio_set(pc);
        }
        let msb = params::SETUP_STUDIO_SET_BS_MSB;
        let selects: Vec<_> = drain_dt1s(&mut dev)
            .into_iter()
            .filter(|(a, _)| *a == msb)
            .collect();
        assert_eq!(selects, vec![(msb, vec![85, 0, 9])]);
    }

    #[test]
    fn each_of_two_queued_dt1s_at_one_address_opens_its_echo_window() {
        let x = params::part_address(0, part::PAN);
        let mut dev = DeviceState::new(0x10);
        dev.send_dt1(&x, &[1, 2]);
        dev.send_dt1(&x, &[3]); // inside the block: appended
        assert_eq!(dev.queue.len(), 2);
        assert!(dev.drain(0.0).is_some());
        // An incoming DT1 past the window removes the first window.
        assert!(dev.handle_dt1(&x, &[5], 200.0));
        assert!(dev.drain(1000.0).is_some());
        // The second DT1's echo is still recognised.
        assert!(!dev.handle_dt1(&x, &[3], 1050.0));
    }

    #[test]
    fn disjoint_writes_all_queue() {
        let mut dev = DeviceState::new(0x10);
        let start = Address::new(0x19, 0, 0, 0);
        for i in 0..1000u32 {
            let off = DataSize::from_value(i).unwrap();
            dev.send_dt1(&start.offset(*off.as_bytes()), &[1]);
        }
        assert_eq!(dev.queue.len(), 1000);
    }

    #[test]
    fn a_queued_write_keeps_the_previous_writes_echo_window() {
        let pan = params::part_address(0, part::PAN);
        let mut dev = DeviceState::new(0x10);
        dev.set_part_pan(0, 1);
        assert!(dev.drain(0.0).is_some());
        dev.set_part_pan(0, 2);
        // The echo of the first write arrives while the second is queued.
        assert!(!dev.handle_dt1(&pan, &[1], 20.0));
        assert_eq!(dev.state().parts[0].pan, 2);
    }

    #[test]
    fn drain_respects_throttle() {
        let mut dev = DeviceState::new(0x10);
        dev.set_part_level(0, 100);
        dev.set_part_pan(0, 64);

        // First drain should succeed.
        assert!(dev.drain(0.0).is_some());
        // Second drain within throttle window should fail.
        assert!(dev.drain(10.0).is_none());
        // After throttle window.
        assert!(dev.drain(50.0).is_some());
    }

    #[test]
    fn echo_suppression() {
        let mut dev = DeviceState::new(0x10);
        dev.set_part_level(0, 100);

        // Drain to stamp the echo tracker.
        let _msg = dev.drain(0.0);

        // Incoming DT1 for the same address within the window should be suppressed.
        let addr = params::part_address(0, part::LEVEL);
        assert!(!dev.handle_dt1(&addr, &[50], 50.0));
        assert_eq!(dev.state().parts[0].level, 100); // Unchanged.

        // After the window, it should be accepted.
        assert!(dev.handle_dt1(&addr, &[50], 200.0));
        assert_eq!(dev.state().parts[0].level, 50);
    }

    #[test]
    fn long_dt1_is_split_into_messages_of_at_most_256_bytes() {
        let mut dev = DeviceState::new(0x10);
        let start = Address::new(0x19, 0x00, 0x7F, 0x00);
        let data: Vec<u8> = (0..500).map(|i| (i % 128) as u8).collect();
        dev.send_dt1(&start, &data);

        let sent = drain_until(&mut dev, 0.0, 1_000.0);
        assert!(sent.len() > 1);
        let mut joined = Vec::new();
        for msg in &sent {
            assert!(msg.len() <= 256, "{} bytes", msg.len());
            let dt1 = sysex::parse_dt1(msg).unwrap();
            // Each part starts where the previous one ended (7-bit carry).
            assert_eq!(dt1.address.value(), start.value() + joined.len() as u32);
            joined.extend(dt1.data);
        }
        assert_eq!(joined, data);
    }

    #[test]
    fn echo_window_starts_when_that_dt1_is_sent() {
        let mut dev = DeviceState::new(0x10);
        for part in 0..5 {
            dev.set_part_level(part, 100);
        }
        // Throttled: the fifth DT1 leaves at 160 ms.
        for now in [0.0, 40.0, 80.0, 120.0, 160.0] {
            assert!(dev.drain(now).is_some());
        }

        // Its echo at 260 ms is 100 ms after its own send: suppressed.
        let addr = params::part_address(4, part::LEVEL);
        assert!(!dev.handle_dt1(&addr, &[50], 260.0));
        assert_eq!(dev.state().parts[4].level, 100);
    }

    #[test]
    fn change_part_tone_sends_the_tone_then_reads_its_name_category_and_mfx_type() {
        let mut dev = DeviceState::new(0x10);
        dev.change_part_tone(0, 89, 64, 12);
        let name = params::tone_name_address(0, ToneType::SnAcoustic);
        let category = params::tone_category_address(0, 89).unwrap();
        let mfx = crate::mfx::mfx_address(0, ToneType::SnAcoustic, 0);
        let sent = drain_until(&mut dev, 0.0, 1_000.0);
        assert_eq!(sent.len(), 4);
        assert_eq!(
            sent[0],
            sysex::build_dt1(
                0x10,
                &params::part_address(0, part::TONE_BANK_MSB),
                &[89, 64, 12]
            )
        );
        assert_eq!(
            sent[1],
            sysex::build_rq1(0x10, &name, &params::TONE_NAME_SIZE)
        );
        assert_eq!(
            sent[2],
            sysex::build_rq1(0x10, &category, &mixer_load::SNA_CATEGORY_READ_SIZE)
        );
        assert_eq!(sent[3], sysex::build_rq1(0x10, &mfx, &DataSize::ONE));
        assert_eq!(dev.state().parts[0].tone_bank_msb, 89);
        assert_eq!(dev.state().parts[0].tone_bank_lsb, 64);
        assert_eq!(dev.state().parts[0].tone_pc, 12);
    }

    #[test]
    fn an_sn_a_tones_instrument_follows_its_edits_and_clears_on_a_tone_change() {
        use crate::sn_acoustic::SnaInstrument;
        let mut dev = DeviceState::new(0x10);
        dev.change_part_tone(0, 89, 64, 12);
        drain_until(&mut dev, 0.0, 1_000.0);
        let category = params::tone_category_address(0, 89).unwrap();
        let mut reply = vec![0u8; mixer_load::SNA_CATEGORY_READ_SIZE.value() as usize];
        reply[mixer_load::category_read_offset(SnaCommonField::InstVariation)] = 0;
        reply[mixer_load::category_read_offset(SnaCommonField::InstNumber)] = 21;
        assert!(dev.handle_dt1(&category, &reply, 1_000.0));
        assert_eq!(
            dev.state().parts[0].sna_instrument,
            Some(SnaInstrument {
                variation: 0,
                number: 21
            })
        );

        let tw = SnaInstrument::TW_ORGAN;
        dev.set_sna_common_param(0, SnaCommonField::InstVariation, 0, tw.variation.into())
            .unwrap();
        dev.set_sna_common_param(0, SnaCommonField::InstNumber, 0, tw.number.into())
            .unwrap();
        assert_eq!(dev.state().parts[0].sna_instrument, Some(tw));

        dev.change_part_tone(0, 89, 64, 13);
        assert_eq!(dev.state().parts[0].sna_instrument, None);
    }

    #[test]
    fn reread_part_reads_the_part_dump_then_its_tone() {
        let mut dev = DeviceState::new(0x10);
        dev.change_part_tone(0, 87, 64, 3);
        drain_until(&mut dev, 0.0, 1_000.0);
        dev.reread_part(0);
        let (dump_at, dump_size) = MixerBlock::Part(0).request().unwrap();
        let sent = drain_until(&mut dev, 2_000.0, 3_000.0);
        assert_eq!(sent, [sysex::build_rq1(0x10, &dump_at, &dump_size)]);

        // The reply names a new tone; its name, category and MFX Type follow.
        let mut dump = vec![0u8; 0x2A];
        dump[0x06..0x09].copy_from_slice(&[89, 64, 12]);
        assert!(dev.handle_dt1(&dump_at, &dump, 3_000.0));
        assert_eq!(dev.state().parts[0].tone_bank_msb, 89);
        let name = params::tone_name_address(0, ToneType::SnAcoustic);
        let category = params::tone_category_address(0, 89).unwrap();
        let mfx = crate::mfx::mfx_address(0, ToneType::SnAcoustic, 0);
        let sent = drain_until(&mut dev, 3_100.0, 4_000.0);
        assert_eq!(
            sent,
            [
                sysex::build_rq1(0x10, &name, &params::TONE_NAME_SIZE),
                sysex::build_rq1(0x10, &category, &mixer_load::SNA_CATEGORY_READ_SIZE),
                sysex::build_rq1(0x10, &mfx, &DataSize::ONE),
            ]
        );
    }

    #[test]
    fn the_late_reply_to_a_dropped_read_is_stale_once_and_only_for_a_while() {
        const N: usize = params::TONE_NAME_SIZE.value() as usize;
        let mut dev = DeviceState::new(0x10);
        dev.change_part_tone(0, 89, 64, 1);
        let name = params::tone_name_address(0, ToneType::SnAcoustic);
        assert!(!dev.take_stale_reply(&name, N));
        drain_until(&mut dev, 0.0, 200.0); // the select and both reads left
        dev.change_part_tone(0, 89, 64, 2); // drops them
        assert!(
            !dev.take_stale_reply(&name, N + 1),
            "another length is another read"
        );
        assert!(dev.take_stale_reply(&name, N));
        assert!(!dev.take_stale_reply(&name, N), "once");

        // A reply that never comes is forgotten.
        dev.change_part_tone(0, 89, 64, 3);
        drain_until(&mut dev, 300.0, 500.0);
        dev.change_part_tone(0, 89, 64, 4);
        drain_until(&mut dev, 600.0, 10_000.0);
        assert!(!dev.take_stale_reply(&name, N));
    }

    #[test]
    fn reread_part_twice_queues_one_read() {
        let mut dev = DeviceState::new(0x10);
        dev.reread_part(2);
        dev.reread_part(2);
        assert_eq!(drain_until(&mut dev, 0.0, 100.0).len(), 1);
    }

    #[test]
    fn reread_part_block_reads_all_a_part_init_resets() {
        let mut dev = DeviceState::new(0x10);
        dev.reread_part_block(4);
        let rq1 = |block: MixerBlock| {
            let (at, size) = block.request().unwrap();
            sysex::build_rq1(0x10, &at, &size)
        };
        assert_eq!(
            drain_until(&mut dev, 0.0, 1_000.0),
            [
                rq1(MixerBlock::Part(4)),
                rq1(MixerBlock::PartSettings(4)),
                rq1(MixerBlock::PartSurround(4)),
            ]
        );

        // The settings' reply reaches the state the Part settings drawer shows.
        let (at, size) = MixerBlock::PartSettings(4).request().unwrap();
        let mut data = vec![0u8; size.value() as usize];
        let rx_pc = PartSetting::RxProgramChange.address(4).unwrap();
        data[(rx_pc.value() - at.value()) as usize] = 0;
        let settings = |dev: &DeviceState| {
            dev.state().parts[4]
                .settings
                .get(PartSetting::RxProgramChange)
        };
        assert_eq!(settings(&dev), 1, "Rx PC is ON before the read");
        assert!(dev.handle_dt1(&at, &data, 1_000.0));
        assert_eq!(settings(&dev), 0);
    }

    #[test]
    fn a_reported_part_select_changes_the_tone_and_reads_it() {
        // The Device service reads a Part's dump after its tone changed on
        // the device, and relays the reply to its raw clients; no read of
        // this state matches it.
        let mut dev = DeviceState::new(0x10);
        dev.change_part_tone(0, 95, 70, 45);
        drain_until(&mut dev, 0.0, 1_000.0);
        let dump_at = params::part_address(0, part::RECEIVE_CHANNEL);
        assert!(dev.handle_relayed_dt1(&dump_at, &part_dump(87, 0, 8, 100), 1_000.0));
        let p = &dev.state().parts[0];
        assert_eq!((p.tone_bank_msb, p.tone_bank_lsb, p.tone_pc), (87, 0, 8));
        assert_eq!(p.tone_name, "", "the old tone's name is dropped");

        let name = params::tone_name_address(0, ToneType::PcmSynth);
        let category = params::tone_category_address(0, 87).unwrap();
        let mfx = crate::mfx::mfx_address(0, ToneType::PcmSynth, 0);
        assert_eq!(
            drain_until(&mut dev, 1_000.0, 2_000.0),
            [
                sysex::build_rq1(0x10, &name, &params::TONE_NAME_SIZE),
                sysex::build_rq1(0x10, &category, &DataSize::ONE),
                sysex::build_rq1(0x10, &mfx, &DataSize::ONE),
            ]
        );
        assert!(dev.handle_dt1(&name, b"JP8 String  ", 2_000.0));
        assert_eq!(dev.state().parts[0].tone_name, "JP8 String");
    }

    #[test]
    fn a_reported_select_the_state_holds_changes_nothing() {
        let mut dev = DeviceState::new(0x10);
        dev.change_part_tone(1, 95, 70, 45);
        drain_until(&mut dev, 0.0, 1_000.0);
        let dump_at = params::part_address(1, part::RECEIVE_CHANNEL);
        let before = dev.state().parts[1].clone();
        assert!(!dev.handle_relayed_dt1(&dump_at, &part_dump(95, 70, 45, 100), 1_000.0));
        assert_eq!(
            dev.state().parts[1],
            before,
            "only the select is taken, and it is what the state holds"
        );
        assert!(
            drain_until(&mut dev, 1_000.0, 2_000.0).is_empty(),
            "no reads are queued"
        );
    }

    #[test]
    fn a_reported_select_drops_the_pending_reads_of_the_old_tone() {
        let mut dev = DeviceState::new(0x10);
        dev.change_part_tone(0, 89, 64, 12); // sends the select, then reads
        drain_until(&mut dev, 0.0, 200.0);
        // Before the reads' answers come back, the device holds another tone.
        let dump_at = params::part_address(0, part::RECEIVE_CHANNEL);
        assert!(dev.handle_relayed_dt1(&dump_at, &part_dump(95, 70, 45, 100), 300.0));

        // The late answers are of the tone before: neither is taken.
        let old_name = params::tone_name_address(0, ToneType::SnAcoustic);
        assert!(!dev.handle_relayed_dt1(&old_name, b"Old Name    ", 350.0));
        assert_ne!(dev.state().parts[0].tone_name, "Old Name");

        // What leaves is the new tone's reads.
        let name = params::tone_name_address(0, ToneType::SnSynth);
        let category = params::tone_category_address(0, 95).unwrap();
        let mfx = crate::mfx::mfx_address(0, ToneType::SnSynth, 0);
        assert_eq!(
            drain_until(&mut dev, 300.0, 1_000.0),
            [
                sysex::build_rq1(0x10, &name, &params::TONE_NAME_SIZE),
                sysex::build_rq1(0x10, &category, &DataSize::ONE),
                sysex::build_rq1(0x10, &mfx, &DataSize::ONE),
            ]
        );
    }

    #[test]
    fn change_part_tone_shows_factory_name_until_read_back() {
        let mut dev = DeviceState::new(0x10);
        dev.change_part_tone(0, 89, 64, 0);
        assert_eq!(dev.state().parts[0].tone_name, "Full Grand 1");
        dev.change_part_tone(0, 87, 0, 0); // User bank: no factory name
        assert_eq!(dev.state().parts[0].tone_name, "");
    }

    #[test]
    fn rename_tone_writes_padded_name_for_tone_type() {
        let mut dev = DeviceState::new(0x10);
        dev.change_part_tone(1, 95, 0, 0); // SN Synth
        drain_until(&mut dev, 0.0, 200.0); // Tone change, name and category reads
        assert!(dev.rename_tone(1, "My Pad"));
        assert_eq!(dev.state().parts[1].tone_name, "My Pad");
        let addr = params::tone_name_address(1, ToneType::SnSynth);
        assert_eq!(
            dev.drain(300.0).unwrap(),
            sysex::build_dt1(0x10, &addr, b"My Pad      ")
        );
    }

    #[test]
    fn rename_tone_unknown_bank_sends_nothing() {
        let mut dev = DeviceState::new(0x10);
        dev.change_part_tone(0, 0, 0, 0);
        let _ = (dev.drain(0.0), dev.drain(100.0), dev.drain(200.0));
        assert!(!dev.rename_tone(0, "X"));
        assert!(dev.drain(300.0).is_none());
    }

    #[test]
    fn set_mfx_header_param_writes_the_tone_types_mfx_block() {
        use crate::mfx::MfxHeaderField;
        let mut dev = DeviceState::new(0x10);
        dev.set_mfx_header_param(0, ToneType::SnAcoustic, MfxHeaderField::Type, 0, 5)
            .unwrap();
        assert_eq!(
            dev.drain(0.0).unwrap(),
            sysex::build_dt1(0x10, &Address::new(0x19, 0x02, 0x02, 0x00), &[5])
        );
        dev.set_mfx_header_param(0, ToneType::PcmDrum, MfxHeaderField::ControlAssign, 3, 7)
            .unwrap();
        // PCM Drum MFX block at `10 02 00`, Control Assign 4 at `00 10`.
        assert_eq!(
            dev.drain(100.0).unwrap(),
            sysex::build_dt1(0x10, &Address::new(0x19, 0x10, 0x02, 0x10), &[7])
        );
    }

    #[test]
    fn set_mfx_type_also_sends_the_types_defaults() {
        let mut dev = DeviceState::new(0x10);
        let slots = dev.set_mfx_type(0, ToneType::SnSynth, 34).unwrap();
        assert_eq!(slots, crate::mfx_params::default_slots(34).unwrap());
        // SN-S MFX block at `19 01 02 00`: type at `00`, then Control
        // Assign 1-4 (OFF) at `0D` and the 32 parameters from `11`.
        assert_eq!(
            dev.drain(0.0).unwrap(),
            sysex::build_dt1(0x10, &Address::new(0x19, 0x01, 0x02, 0x00), &[34])
        );
        let mut data = vec![0; 4];
        data.extend(slots.iter().flat_map(|&v| crate::mfx::encode_mfx_param(v)));
        assert_eq!(
            dev.drain(100.0).unwrap(),
            sysex::build_dt1(0x10, &Address::new(0x19, 0x01, 0x02, 0x0D), &data)
        );
        assert!(dev.set_mfx_type(0, ToneType::SnSynth, 68).is_none());
        assert!(dev.drain(200.0).is_none());
    }

    #[test]
    fn set_pcmd_kit_level_writes_the_kit_common() {
        let mut dev = DeviceState::new(0x10);
        dev.set_pcmd_kit_level(1, 100);
        // Part 2: PCM Drum Kit Common at `19 30 00 00`, Kit Level at `00 0C`.
        assert_eq!(
            dev.drain(0.0).unwrap(),
            sysex::build_dt1(0x10, &Address::new(0x19, 0x30, 0x00, 0x0C), &[100])
        );
    }

    #[test]
    fn set_pcmd_partial_field_writes_the_keys_partial() {
        use crate::pcm_drum::PcmdPartialField;
        let mut dev = DeviceState::new(0x10);
        dev.set_pcmd_partial_field(0, 22, PcmdPartialField::TvfCutoffFrequency, 0, 90)
            .unwrap();
        // Part 1, key 22: Partial at `10 12 00`, TVF Cutoff Frequency at `01 23`.
        assert_eq!(
            dev.drain(0.0).unwrap(),
            sysex::build_dt1(0x10, &Address::new(0x19, 0x10, 0x13, 0x23), &[90])
        );
    }

    #[test]
    fn set_mfx_nib_param_writes_the_tone_types_mfx_block() {
        let mut dev = DeviceState::new(0x10);
        dev.set_mfx_nib_param(4, ToneType::SnSynth, 1, 0x1234);
        assert_eq!(
            dev.drain(0.0).unwrap(),
            sysex::build_dt1(
                0x10,
                &Address::new(0x1A, 0x01, 0x02, 0x15),
                &crate::mfx::encode_mfx_param(0x1234)
            )
        );
    }

    #[test]
    fn build_mfx_request_reads_the_tone_types_mfx_block() {
        let dev = DeviceState::new(0x10);
        assert_eq!(
            dev.build_mfx_request(0, ToneType::SnSynth),
            sysex::build_rq1(
                0x10,
                &Address::new(0x19, 0x01, 0x02, 0x00),
                &crate::mfx::MFX_BLOCK_SIZE
            )
        );
    }

    #[test]
    fn rename_studio_set_writes_sixteen_chars() {
        let mut dev = DeviceState::new(0x10);
        dev.rename_studio_set("A Much Too Long Studio Set Name");
        assert_eq!(dev.state().studio_set_name, "A Much Too Long");
        assert_eq!(
            dev.drain(0.0).unwrap(),
            sysex::build_dt1(0x10, &params::STUDIO_SET_NAME, b"A Much Too Long ")
        );
    }

    #[test]
    fn toggle_mute() {
        let mut dev = DeviceState::new(0x10);
        assert!(!dev.state().parts[0].muted);
        dev.toggle_part_mute(0);
        assert!(dev.state().parts[0].muted);
        dev.toggle_part_mute(0);
        assert!(!dev.state().parts[0].muted);
    }

    #[test]
    fn handle_dt1_updates_state() {
        let mut dev = DeviceState::new(0x10);
        let addr = params::part_address(3, part::PAN);
        assert!(dev.handle_dt1(&addr, &[100], 0.0));
        assert_eq!(dev.state().parts[3].pan, 100);
    }

    #[test]
    fn preview_toggle() {
        let mut dev = DeviceState::new(0x10);
        assert_eq!(dev.state().preview_part, 0);

        // Start preview on part 1.
        dev.preview_toggle(1);
        assert_eq!(dev.state().preview_part, 1);
        assert_eq!(dev.queue.len(), 1);

        // Toggle same part → stops.
        dev.preview_toggle(1);
        assert_eq!(dev.state().preview_part, 0);

        // Toggle different part while another is active.
        dev.queue.clear();
        dev.preview_start(3);
        assert_eq!(dev.state().preview_part, 3);
        dev.preview_toggle(5);
        assert_eq!(dev.state().preview_part, 5);
    }

    #[test]
    fn snd_note_setters_reject_keys_outside_the_kit() {
        use crate::sn_drum::{SND_FIRST_KEY, SND_LAST_KEY};
        let mut dev = DeviceState::new(0x10);
        for key in [SND_FIRST_KEY - 1, SND_LAST_KEY + 1] {
            assert!(
                dev.set_snd_note_param(0, key, SndNoteField::Level, 100)
                    .is_err()
            );
            assert!(
                dev.set_snd_note_param(0, key, SndNoteField::InstNumber, 1)
                    .is_err()
            );
        }
        assert!(!dev.has_pending());
        assert!(
            dev.set_snd_note_param(0, SND_LAST_KEY, SndNoteField::Level, 100)
                .is_ok()
        );
        assert!(dev.has_pending());
    }

    #[test]
    fn system_setters_send_each_field_as_a_dt1_at_its_address() {
        use crate::system::SystemField;
        let mut dev = DeviceState::new(0x10);
        dev.set_system_field(SystemField::MasterTune, 1103).unwrap();
        dev.set_system_field(SystemField::SystemTempo, 121).unwrap();
        dev.set_system_field(SystemField::UsbAudioSamplingRate, 1)
            .unwrap();
        for (now, offset, data) in [
            (0.0, 0x00, vec![0x00, 0x04, 0x04, 0x0F]),
            (100.0, 0x26, vec![0x07, 0x09]),
            (200.0, 0x2E, vec![0x01]),
        ] {
            assert_eq!(
                dev.drain(now),
                Some(sysex::build_dt1(
                    0x10,
                    &Address::new(0x02, 0x00, 0x00, offset),
                    &data
                ))
            );
        }
    }

    #[test]
    fn a_system_value_out_of_range_sends_nothing() {
        use crate::system::SystemField;
        let mut dev = DeviceState::new(0x10);
        assert!(dev.set_system_field(SystemField::SystemTempo, 19).is_err());
        assert!(!dev.has_pending());
    }

    #[test]
    fn system_common_reads_with_the_discovered_device_id() {
        let dev = DeviceState::new(0x11);
        assert_eq!(
            dev.build_system_common_request(),
            crate::system::build_read_request(0x11)
        );
        assert_eq!(dev.build_system_common_request()[2], 0x11);
    }

    #[test]
    fn snd_setters_write_each_field_at_its_address() {
        let mut dev = DeviceState::new(0x10);
        dev.set_snd_common_param(0, SndCommonField::AmbienceLevel, 80);
        dev.set_snd_note_param(0, 28, SndNoteField::InstNumber, 0x1FF)
            .unwrap();
        // Part 1: SN-D Common Ambience Level at `19 03 00 11`; key 28's
        // Note at `03 11 00`, Inst Number (4 nibbles) at `00 00`.
        assert_eq!(
            dev.drain(0.0),
            Some(sysex::build_dt1(
                0x10,
                &Address::new(0x19, 0x03, 0x00, 0x11),
                &[80]
            ))
        );
        assert_eq!(
            dev.drain(100.0),
            Some(sysex::build_dt1(
                0x10,
                &Address::new(0x19, 0x03, 0x11, 0x00),
                &[0x00, 0x01, 0x0F, 0x0F]
            ))
        );
    }

    #[test]
    fn pcmd_partial_setters_reject_keys_outside_the_kit() {
        use crate::pcm_drum::{PCMD_FIRST_KEY, PCMD_LAST_KEY, PcmdPartialField, PcmdWmtField};
        let mut dev = DeviceState::new(0x10);
        for key in [PCMD_FIRST_KEY - 1, PCMD_LAST_KEY + 1] {
            assert!(
                dev.set_pcmd_partial_field(0, key, PcmdPartialField::Level, 0, 1)
                    .is_err()
            );
            assert!(
                dev.set_pcmd_wmt_param(0, key, 0, PcmdWmtField::WaveNumberL, 1)
                    .is_err()
            );
        }
        assert!(!dev.has_pending());
        assert!(
            dev.set_pcmd_partial_field(0, PCMD_FIRST_KEY, PcmdPartialField::Level, 0, 1)
                .is_ok()
        );
        assert!(dev.has_pending());
    }

    #[test]
    fn pcmd_wmt_param_sends_nibblized_fields_as_four_bytes() {
        use crate::pcm_drum::PcmdWmtField;
        let mut dev = DeviceState::new(0x10);
        dev.set_pcmd_wmt_param(0, 21, 3, PcmdWmtField::WaveNumberR, 0x1234)
            .unwrap();
        dev.set_pcmd_wmt_param(0, 21, 0, PcmdWmtField::Level, 100)
            .unwrap();
        // Part 1, key 21: WMT4 Wave Number R at `01 02`, WMT1 Level at `00 39`.
        assert_eq!(
            dev.drain(0.0),
            Some(sysex::build_dt1(
                0x10,
                &Address::new(0x19, 0x10, 0x11, 0x02),
                &[1, 2, 3, 4]
            ))
        );
        assert_eq!(
            dev.drain(100.0),
            Some(sysex::build_dt1(
                0x10,
                &Address::new(0x19, 0x10, 0x10, 0x39),
                &[100]
            ))
        );
    }

    #[test]
    fn pcms_setters_write_each_field_at_its_address() {
        let mut dev = DeviceState::new(0x10);
        dev.set_pcms_common_param(0, PcmsCommonField::MatrixControlSens1, 2, 70)
            .unwrap();
        dev.set_pcms_pmt_param(0, PcmsPmtField::PartialSwitch, 3, 1)
            .unwrap();
        dev.set_pcms_partial_param(0, 1, PcmsPartialField::Lfo1Rate, 0, 0x95)
            .unwrap();
        dev.set_pcms_partial_param(0, 3, PcmsPartialField::LfoStep, 15, 100)
            .unwrap();
        // Part 1: Common Matrix Control 3 Sens 1 at `00 00 3F`; PMT4
        // Partial Switch at `00 10 20`; Partial 2 LFO1 Rate (2 nibbles) at
        // `00 22 6E`; Partial 4 LFO Step 16 at `00 27 19`.
        let expected = [
            (Address::new(0x19, 0x00, 0x00, 0x3F), vec![70]),
            (Address::new(0x19, 0x00, 0x10, 0x20), vec![1]),
            (Address::new(0x19, 0x00, 0x22, 0x6E), vec![0x09, 0x05]),
            (Address::new(0x19, 0x00, 0x27, 0x19), vec![100]),
        ];
        for (i, (addr, data)) in expected.into_iter().enumerate() {
            assert_eq!(
                dev.drain(100.0 * i as f64),
                Some(sysex::build_dt1(0x10, &addr, &data))
            );
        }
        assert!(
            dev.set_pcms_partial_param(0, 0, PcmsPartialField::TvaEnvLevel, 3, 0)
                .is_err()
        );
    }

    #[test]
    fn sna_setter_writes_each_field_at_its_address() {
        let mut dev = DeviceState::new(0x10);
        dev.set_sna_common_param(0, SnaCommonField::ModifyParameter, 31, 50)
            .unwrap();
        dev.set_sna_common_param(0, SnaCommonField::PhraseNumber, 0, 0x2A)
            .unwrap();
        // Part 1: SN-A Common at `19 02 00 00`; Modify Parameter 32 at
        // `00 41`, Phrase Number (2 nibbles) at `00 1C`.
        assert_eq!(
            dev.drain(0.0),
            Some(sysex::build_dt1(
                0x10,
                &Address::new(0x19, 0x02, 0x00, 0x41),
                &[50]
            ))
        );
        assert_eq!(
            dev.drain(100.0),
            Some(sysex::build_dt1(
                0x10,
                &Address::new(0x19, 0x02, 0x00, 0x1C),
                &[0x02, 0x0A]
            ))
        );
        assert!(
            dev.set_sna_common_param(0, SnaCommonField::ModifyParameter, 32, 0)
                .is_err()
        );
    }

    #[test]
    fn set_mixer_field_writes_surround_common() {
        let mut dev = DeviceState::new(0x10);
        let common = dev.mixer_scope(MixerScopeKind::Common, 0);
        dev.set_mixer_field(common, MixerField::SurroundDepth, 80)
            .unwrap();
        assert_eq!(dev.state().surround.depth, 80);
        // Motional Surround at `18 00 08 00`, Depth at `00 0C`.
        assert_eq!(
            dev.drain(0.0),
            Some(sysex::build_dt1(
                0x10,
                &Address::new(0x18, 0x00, 0x08, 0x0C),
                &[80]
            ))
        );
    }

    // -- SN Synth Tone cache ------------------------------------------------

    /// The RQ1 that reads `part`'s `block`.
    fn sns_request(part: u8, block: SnsBlock) -> Vec<u8> {
        sysex::build_rq1(0x10, &block.address(part), &block.size())
    }

    /// A reply for `block` whose every byte is `fill`, with tone name
    /// "Reply" in a Common block.
    fn sns_reply(block: SnsBlock, fill: u8) -> Vec<u8> {
        let mut data = match block {
            SnsBlock::Common => vec![fill; sn_synth::SNS_COMMON_SIZE],
            SnsBlock::Partial(_) => vec![fill; sn_synth::SNS_PARTIAL_SIZE],
        };
        if block == SnsBlock::Common {
            data[..12].copy_from_slice(b"Reply       ");
        }
        data
    }

    /// How many of `sent` are SN Synth block requests for `part`.
    fn sns_requests_in(sent: &[Vec<u8>], part: u8) -> usize {
        let requests = SnsBlock::ALL.map(|b| sns_request(part, b));
        sent.iter().filter(|m| requests.contains(m)).count()
    }

    /// Everything `dev` sends from `from_ms` until `until_ms`, draining
    /// every 10 ms; `now` ends at `until_ms`.
    fn drain_until(dev: &mut DeviceState, from_ms: f64, until_ms: f64) -> Vec<Vec<u8>> {
        let mut sent = Vec::new();
        let mut now = from_ms;
        while now <= until_ms {
            if let Some(msg) = dev.drain(now) {
                sent.push(msg);
            }
            now += 10.0;
        }
        sent
    }

    /// A device with SN Synth Tone (95, 64, 3) on part 3 whose read started.
    fn loading_sns(part: u8) -> DeviceState {
        let mut dev = DeviceState::new(0x10);
        let p = &mut dev.state_mut().parts[part as usize];
        (p.tone_bank_msb, p.tone_bank_lsb, p.tone_pc) = (95, 64, 3);
        assert!(dev.load_sns_tone(part));
        dev
    }

    #[test]
    fn sns_tone_parses_once_every_block_arrived() {
        let mut dev = loading_sns(2);
        assert!(!dev.load_sns_tone(2), "the same tone is read once");
        assert_eq!(
            drain_until(&mut dev, 0.0, 200.0),
            SnsBlock::ALL.map(|b| sns_request(2, b)).to_vec()
        );

        for block in SnsBlock::ALL {
            assert_eq!(dev.sns_tone(2), None);
            // Another part's block isn't this part's.
            assert!(!dev.handle_dt1(&block.address(5), &sns_reply(block, 1), 0.0));
            let reply = sns_reply(block, 0x20);
            assert!(dev.handle_dt1(&block.address(2), &reply, 0.0));
        }

        let tone = dev.sns_tone(2).unwrap();
        assert_eq!(
            tone.common,
            sn_synth::parse_sns_common(&sns_reply(SnsBlock::Common, 0x20)).unwrap()
        );
        assert_eq!(tone.common.tone_name, "Reply");
        for partial in &tone.partials {
            assert_eq!(partial.filter_cutoff, 0x20);
        }
        assert_eq!(dev.sns_tone(5), None);
    }

    #[test]
    fn sns_edits_show_in_the_cached_tone() {
        let mut dev = loading_sns(0);
        drain_until(&mut dev, 0.0, 200.0);
        for block in SnsBlock::ALL {
            dev.handle_dt1(&block.address(0), &sns_reply(block, 0), 300.0);
        }

        dev.set_sns_common_param(0, SnsCommonField::ToneLevel, 99);
        dev.set_sns_partial_param(0, 1, SnsPartialField::FilterCutoff, 77);
        dev.set_sns_partial_param(0, 2, SnsPartialField::WaveNumber, 1234);

        let tone = dev.sns_tone(0).unwrap();
        assert_eq!(tone.common.tone_level, 99);
        assert_eq!(tone.partials[0].filter_cutoff, 0);
        assert_eq!(tone.partials[1].filter_cutoff, 77);
        assert_eq!(tone.partials[2].wave_number, 1234);

        // Each edit goes out once, as encoded for the cache.
        let sent = drain_until(&mut dev, 1000.0, 1200.0);
        assert!(sent.contains(&sysex::build_dt1(
            0x10,
            // Partial 3 Wave Number at `00 35`, as 4 nibbles.
            &Address::new(0x19, 0x01, 0x22, 0x35),
            &[0x00, 0x04, 0x0D, 0x02],
        )));
        assert_eq!(sent.len(), 3);
    }

    #[test]
    fn a_lost_sns_reply_is_requested_again() {
        let mut dev = loading_sns(3);
        drain_until(&mut dev, 0.0, 200.0);
        let lost = SnsBlock::Partial(1);
        for block in SnsBlock::ALL.into_iter().filter(|&b| b != lost) {
            dev.handle_dt1(&block.address(3), &sns_reply(block, 0), 300.0);
        }
        assert_eq!(dev.sns_tone(3), None);

        // Partial 2's request went out at 80 ms; nothing is resent before
        // its reply times out.
        assert!(drain_until(&mut dev, 300.0, 80.0 + REPLY_TIMEOUT_MS - 10.0).is_empty());
        assert_eq!(
            drain_until(&mut dev, 80.0 + REPLY_TIMEOUT_MS, 3000.0),
            vec![sns_request(3, lost)]
        );

        dev.handle_dt1(&lost.address(3), &sns_reply(lost, 0), 3000.0);
        assert!(dev.sns_tone(3).is_some());
        assert!(drain_until(&mut dev, 3000.0, 20_000.0).is_empty());
    }

    #[test]
    fn sns_retries_are_bounded() {
        let mut dev = loading_sns(0);
        let sent = drain_until(&mut dev, 0.0, 60_000.0);
        let tries = 1 + MAX_RETRIES as usize;
        assert_eq!(sent.len(), SnsBlock::ALL.len() * tries);
        for block in SnsBlock::ALL {
            let request = sns_request(0, block);
            assert_eq!(sent.iter().filter(|m| **m == request).count(), tries);
        }
        assert_eq!(dev.sns_tone(0), None);
    }

    #[test]
    fn reload_reads_the_same_tone_again() {
        let mut dev = loading_sns(2);
        drain_until(&mut dev, 0.0, 200.0);
        for block in SnsBlock::ALL {
            dev.handle_dt1(&block.address(2), &sns_reply(block, 1), 0.0);
        }
        assert!(dev.sns_tone(2).is_some());

        // Edited on the front panel since: the editor reopens.
        dev.reload_sns_tone(2);
        assert_eq!(dev.sns_tone(2), None, "the stale copy is dropped");
        assert_eq!(
            drain_until(&mut dev, 300.0, 600.0),
            SnsBlock::ALL.map(|b| sns_request(2, b)).to_vec()
        );
    }

    #[test]
    fn reload_asks_again_once_retries_are_used_up() {
        let mut dev = loading_sns(0);
        drain_until(&mut dev, 0.0, 60_000.0);
        assert!(drain_until(&mut dev, 60_000.0, 70_000.0).is_empty());
        dev.reload_sns_tone(0);
        assert_eq!(
            sns_requests_in(&drain_until(&mut dev, 70_000.0, 70_500.0), 0),
            SnsBlock::ALL.len()
        );
    }

    #[test]
    fn a_tone_change_stops_the_old_tone_requests() {
        // Queued but not yet sent.
        let mut dev = loading_sns(0);
        dev.change_part_tone(0, 87, 0, 0);
        let sent = drain_until(&mut dev, 0.0, 60_000.0);
        assert_eq!(sns_requests_in(&sent, 0), 0, "no SN Synth read goes out");

        // Sent, awaiting replies.
        let mut dev = loading_sns(0);
        drain_until(&mut dev, 0.0, 200.0);
        dev.change_part_tone(0, 87, 0, 0);
        assert_eq!(
            sns_requests_in(&drain_until(&mut dev, 200.0, 60_000.0), 0),
            0
        );
        assert_eq!(dev.sns_tone(0), None);

        // Changed behind the cache's back (a part dump): the timed-out
        // requests aren't sent again, and the next load reads anew.
        let mut dev = loading_sns(0);
        drain_until(&mut dev, 0.0, 200.0);
        dev.state_mut().parts[0].tone_pc = 4;
        assert!(drain_until(&mut dev, 200.0, 60_000.0).is_empty());
        assert!(dev.load_sns_tone(0));
    }

    // -- Mixer load ---------------------------------------------------------

    /// Answer every RQ1 `dev` sends until `until_ms` from `memory` (a
    /// block's bytes by start address, zeros elsewhere), draining every
    /// 10 ms. Returns the addresses read.
    fn serve(
        dev: &mut DeviceState,
        memory: &HashMap<Address, Vec<u8>>,
        until_ms: f64,
    ) -> Vec<Address> {
        let mut read = Vec::new();
        let mut now = 0.0;
        while now <= until_ms {
            if let Some(msg) = dev.drain(now)
                && msg[6] == 0x11
            {
                let address = Address::new(msg[7], msg[8], msg[9], msg[10]);
                let size = DataSize::new(msg[11], msg[12], msg[13], msg[14]).value();
                let data = memory
                    .get(&address)
                    .cloned()
                    .unwrap_or_else(|| vec![0; size as usize]);
                dev.handle_dt1(&address, &data, now);
                read.push(address);
            }
            now += 10.0;
        }
        read
    }

    /// A part mixer dump playing tone `msb`/`lsb`/`pc` at `level`.
    fn part_dump(msb: u8, lsb: u8, pc: u8, level: u8) -> Vec<u8> {
        let mut data = vec![0; params::PART_MIXER_SIZE.value() as usize];
        data[0x06..0x0A].copy_from_slice(&[msb, lsb, pc, level]);
        data[0x27] = 33; // Chorus send
        data[0x29] = 4; // Output assign
        data
    }

    #[test]
    fn load_mixer_reads_the_device_state() {
        // Part 3 plays User PCM tone 5; part 10 an SN-D kit using Comp+EQ.
        let memory = HashMap::from([
            (params::SYSTEM_MASTER_LEVEL, vec![90]),
            (params::STUDIO_SET_NAME, b"My Set          ".to_vec()),
            (
                params::part_address(2, part::RECEIVE_CHANNEL),
                part_dump(87, 0, 5, 77),
            ),
            (
                params::part_address(9, part::RECEIVE_CHANNEL),
                part_dump(88, 64, 0, 100),
            ),
            (
                params::tone_name_address(2, ToneType::PcmSynth),
                b"User Lead   ".to_vec(),
            ),
            (params::tone_category_address(2, 87).unwrap(), vec![7]),
            (crate::mfx::mfx_address(2, ToneType::PcmSynth, 0), vec![34]),
            (crate::mfx::mfx_address(9, ToneType::SnDrum, 0), vec![0]),
            (
                params::chorus_address(params::chorus::TYPE),
                vec![2, 100, 3, 1],
            ),
            (params::REVERB_SWITCH, vec![1]),
            (params::reverb_address(params::reverb::TYPE), vec![3, 80, 2]),
            (params::EXT_PART_LEVEL, vec![55, 12, 34, 1]),
            (params::DRUM_COMP_EQ_SWITCH, vec![1, 9, 1, 2, 3, 4, 5, 6]),
            (
                params::TONE_CONTROL_1_SOURCE,
                vec![1, 74, 96, 97, 0x06, 0x00],
            ),
            (
                params::studio_set_midi_address(0, params::studio_set_midi::PHASE_LOCK),
                vec![1],
            ),
            (
                params::studio_set_midi_address(9, params::studio_set_midi::PHASE_LOCK),
                vec![1],
            ),
            (
                params::studio_set_midi_address(15, params::studio_set_midi::PHASE_LOCK),
                vec![1],
            ),
        ]);
        let mut dev = DeviceState::new(0x10);
        dev.load_mixer();
        assert!(dev.mixer_loading());

        let read = serve(&mut dev, &memory, 10_000.0);

        assert!(!dev.mixer_loading());
        let s = dev.state();
        assert_eq!((s.master_level, s.studio_set_name.as_str()), (90, "My Set"));
        let p = &s.parts[2];
        assert_eq!((p.tone_bank_msb, p.tone_pc, p.level), (87, 5, 77));
        assert_eq!((p.chorus_send, p.output_assign), (33, 4));
        assert_eq!((p.tone_name.as_str(), p.tone_category), ("User Lead", 7));
        assert_eq!(s.parts[9].tone_category, crate::svd::DRUMS_CATEGORY);
        assert_eq!(s.parts[2].mfx_type, Some(34), "the Part's MFX Type");
        assert_eq!(s.parts[9].mfx_type, Some(0), "THRU");
        assert_eq!(dev.mfx_type(2), Some(34));
        // Every Part's tone gets its MFX Type read, here a Part on bank 0.
        assert_eq!(s.parts[5].mfx_type, None, "no tone type, nothing to read");
        assert_eq!(
            (
                s.chorus.fx_type,
                s.chorus.level,
                s.chorus.output_assign,
                s.chorus.output
            ),
            (2, 100, 3, 1)
        );
        assert!(s.reverb.enabled);
        assert_eq!(
            (s.reverb.fx_type, s.reverb.level, s.reverb.output),
            (3, 80, 2)
        );
        assert_eq!(
            (
                s.ext_level,
                s.ext_chorus_send,
                s.ext_reverb_send,
                s.ext_muted
            ),
            (55, 12, 34, true)
        );
        assert_eq!(s.drum_comp_eq.output_assigns, [1, 2, 3, 4, 5, 6]);
        let settings = &s.studio_set_settings;
        assert_eq!(settings.tone_control_sources, [1, 74, 96, 97]);
        assert_eq!(settings.tempo, 96);
        let locked: Vec<usize> = (0..16).filter(|&c| settings.phase_lock[c]).collect();
        assert_eq!(locked, [0, 9, 15], "channels 1, 10 and 16 are phase locked");
        let kit = params::comp_eq_block_address_for_bank(9, 88).unwrap();
        assert!(read.contains(&kit), "reads the Comp+EQ part's kit block");
        assert_eq!(read.last(), Some(&kit), "the kit block is read last");
    }

    #[test]
    fn load_mixer_reads_the_part_settings() {
        use crate::part_settings::{self, PartSetting as F};
        let mut dump = part_dump(87, 0, 5, 77);
        dump[0x0B] = 70; // Coarse Tune
        dump[0x11..0x13].copy_from_slice(&[0x07, 0x0F]); // Portamento Time
        dump[0x13] = 90; // Cutoff Offset
        dump[0x1D] = 36; // Key Range Lower
        let mut settings = vec![64; part_settings::SETTINGS_READ_SIZE.value() as usize];
        settings[0] = 2; // Scale Tune Type JUST-MAJ (00 2B)
        settings[0x39 - 0x2B] = 0; // Rx Program Change OFF
        settings[0x43 - 0x2B] = 3; // Velocity Curve Type 3
        let mut reserve = vec![0; 16];
        reserve[2] = 64;
        let memory = HashMap::from([
            (params::part_address(2, part::RECEIVE_CHANNEL), dump),
            (
                params::part_address(2, part_settings::SETTINGS_READ_FROM),
                settings,
            ),
            (part_settings::voice_reserve_read().0, reserve),
        ]);
        let mut dev = DeviceState::new(0x10);
        dev.load_mixer();
        serve(&mut dev, &memory, 10_000.0);

        assert!(dev.mixer_failed_blocks().is_empty());
        let got = |field| dev.part_setting(2, field);
        assert_eq!(got(F::CoarseTune), 70);
        assert_eq!(got(F::PortamentoTime), 0x7F);
        assert_eq!(got(F::CutoffOffset), 90);
        assert_eq!(got(F::KeyRangeLower), 36);
        assert_eq!(got(F::ScaleTuneType), 2);
        assert_eq!(got(F::ScaleTuneC), 64);
        assert_eq!(got(F::RxProgramChange), 0);
        assert_eq!(got(F::VelocityCurve), 3);
        assert_eq!(got(F::VoiceReserve), 64);
        assert_eq!(dev.part_setting(3, F::VoiceReserve), 0);
    }

    #[test]
    fn set_part_setting_sends_each_field_to_its_address() {
        use crate::part_settings::PartSetting as F;
        let mut dev = DeviceState::new(0x10);
        assert_eq!(dev.set_part_setting(4, F::CutoffOffset, 80), Ok(80));
        assert_eq!(dev.part_setting(4, F::CutoffOffset), 80);
        let cutoff = sysex::build_dt1(0x10, &Address::new(0x18, 0x00, 0x24, 0x13), &[80]);
        assert_eq!(dev.drain(0.0), Some(cutoff));

        dev.set_part_setting(4, F::PortamentoTime, 128).unwrap();
        let time = sysex::build_dt1(0x10, &Address::new(0x18, 0x00, 0x24, 0x11), &[8, 0]);
        assert_eq!(dev.drain(1_000.0), Some(time));

        dev.set_part_setting(4, F::VoiceReserve, 10).unwrap();
        let reserve = sysex::build_dt1(0x10, &Address::new(0x18, 0x00, 0x00, 0x1C), &[10]);
        assert_eq!(dev.drain(2_000.0), Some(reserve));
    }

    #[test]
    fn set_part_setting_refuses_a_bad_part_or_value() {
        use crate::part_settings::{PartSetting as F, PartSettingError as E};
        let mut dev = DeviceState::new(0x10);
        assert_eq!(
            dev.set_part_setting(16, F::CutoffOffset, 64),
            Err(E::PartOutOfRange(16))
        );
        assert!(matches!(
            dev.set_part_setting(0, F::OctaveShift, 70),
            Err(E::ValueOutOfRange {
                min: 61,
                max: 67,
                ..
            })
        ));
        assert_eq!(dev.part_setting(0, F::OctaveShift), 64);
        assert!(!dev.has_pending());
    }

    #[test]
    fn a_range_lower_never_goes_above_its_upper() {
        use crate::part_settings::PartSetting as F;
        let mut dev = DeviceState::new(0x10);
        dev.set_part_setting(0, F::KeyRangeUpper, 60).unwrap();
        assert_eq!(dev.set_part_setting(0, F::KeyRangeLower, 72), Ok(60));
        assert_eq!(dev.set_part_setting(0, F::KeyRangeUpper, 40), Ok(60));
        dev.set_part_setting(0, F::VelocityRangeLower, 50).unwrap();
        assert_eq!(dev.set_part_setting(0, F::VelocityRangeUpper, 20), Ok(50));
        let sent = drain_until(&mut dev, 0.0, 10_000.0);
        let lower = sysex::build_dt1(0x10, &F::KeyRangeLower.address(0).unwrap(), &[60]);
        assert!(sent.contains(&lower), "the held-back value is sent");
    }

    #[test]
    fn a_scale_tune_write_follows_what_the_device_does() {
        use crate::part_settings::{self, PartSetting as F};
        let mut dev = DeviceState::new(0x10);
        // An offset makes the Type CUSTOM, unannounced.
        dev.set_part_setting(15, F::ScaleTuneE, 70).unwrap();
        assert_eq!(
            dev.part_setting(15, F::ScaleTuneType),
            part_settings::SCALE_TUNE_CUSTOM
        );
        drain_until(&mut dev, 0.0, 1_000.0);

        // A Type fills the offsets, unannounced: they are read again, after
        // the write.
        dev.set_part_setting(15, F::ScaleTuneType, 2).unwrap();
        let sent = drain_until(&mut dev, 1_000.0, 2_000.0);
        let at = params::part_address(15, part_settings::SETTINGS_READ_FROM);
        let read = sysex::build_rq1(0x10, &at, &part_settings::SETTINGS_READ_SIZE);
        let write = sysex::build_dt1(0x10, &F::ScaleTuneType.address(15).unwrap(), &[2]);
        assert_eq!(sent, vec![write, read]);
        let mut filled = vec![0; part_settings::SETTINGS_READ_SIZE.value() as usize];
        filled[0] = 2;
        filled[2] = 0x50; // C
        assert!(dev.handle_dt1(&at, &filled, 2_000.0));
        assert_eq!(dev.part_setting(15, F::ScaleTuneC), 0x50);
    }

    #[test]
    fn a_part_setting_the_device_sends_is_cached() {
        use crate::part_settings::PartSetting as F;
        let mut dev = DeviceState::new(0x10);
        let at = F::VibratoDepth.address(6).unwrap();
        assert!(dev.handle_dt1(&at, &[20], 0.0));
        assert_eq!(dev.part_setting(6, F::VibratoDepth), 20);
        let reserve = F::VoiceReserve.address(6).unwrap();
        assert!(dev.handle_dt1(&reserve, &[12], 0.0));
        assert_eq!(dev.part_setting(6, F::VoiceReserve), 12);
        // A two-byte DT1 from the device is cached whole.
        let time = F::PortamentoTime.address(6).unwrap();
        assert!(dev.handle_dt1(&time, &[0x05, 0x01], 0.0));
        assert_eq!(dev.part_setting(6, F::PortamentoTime), 0x51);
        // A client's block write is cached byte by byte, nibbles included.
        let time = F::PortamentoTime.address(6).unwrap();
        dev.write_data(&time, &[0x06, 0x04]);
        assert_eq!(dev.part_setting(6, F::PortamentoTime), 0x64);
    }

    #[test]
    fn set_studio_set_field_sends_the_fields_dt1() {
        use crate::studio_set_settings::StudioSetSetting::*;
        let field = |setting, index| StudioSetField::new(setting, index).unwrap();
        let mut dev = DeviceState::new(0x10);

        dev.set_studio_set_field(field(Tempo, 0), 96).unwrap();
        dev.set_studio_set_field(field(ToneControlSource, 1), 74)
            .unwrap();
        dev.set_studio_set_field(field(PhaseLock, 15), 1).unwrap();

        let sent = drain_until(&mut dev, 0.0, 1_000.0);
        let dt1 = |addr: [u8; 4], data: &[u8]| {
            let address = Address::new(addr[0], addr[1], addr[2], addr[3]);
            sysex::build_dt1(0x10, &address, data)
        };
        assert_eq!(
            sent,
            [
                dt1([0x18, 0x00, 0x00, 0x3D], &[0x06, 0x00]),
                dt1([0x18, 0x00, 0x00, 0x3A], &[74]),
                dt1([0x18, 0x00, 0x1F, 0x00], &[1]),
            ]
        );
        let s = &dev.state().studio_set_settings;
        assert_eq!((s.tempo, s.tone_control_sources[1]), (96, 74));
        assert!(s.phase_lock[15]);
    }

    #[test]
    fn set_studio_set_field_refuses_a_value_out_of_range() {
        use crate::studio_set_settings::StudioSetSetting::Tempo;
        let mut dev = DeviceState::new(0x10);
        let tempo = StudioSetField::new(Tempo, 0).unwrap();
        assert!(dev.set_studio_set_field(tempo, 251).is_err());
        assert_eq!(dev.state().studio_set_settings.tempo, 120);
        assert!(!dev.has_pending());
    }

    #[test]
    fn load_mixer_stops_loading_once_retries_are_used_up() {
        let mut dev = DeviceState::new(0x10);
        dev.load_mixer();
        let sent = drain_until(&mut dev, 0.0, 60_000.0);
        assert!(!dev.mixer_loading());
        let master = sysex::build_rq1(0x10, &params::SYSTEM_MASTER_LEVEL, &DataSize::ONE);
        let tries = sent.iter().filter(|m| **m == master).count();
        assert_eq!(tries, 1 + usize::from(MAX_RETRIES));
    }

    /// Drain `dev` from 0 until `until_ms`, answering every RQ1 except the
    /// addresses in `lost` (from `memory`, zeros elsewhere).
    fn serve_but(
        dev: &mut DeviceState,
        memory: &HashMap<Address, Vec<u8>>,
        until_ms: f64,
        lost: &[Address],
    ) {
        let mut now = 0.0;
        while now <= until_ms {
            if let Some(msg) = dev.drain(now)
                && msg[6] == 0x11
            {
                let address = Address::new(msg[7], msg[8], msg[9], msg[10]);
                let size = DataSize::new(msg[11], msg[12], msg[13], msg[14]).value();
                if !lost.contains(&address) {
                    let data = memory
                        .get(&address)
                        .cloned()
                        .unwrap_or_else(|| vec![0; size as usize]);
                    dev.handle_dt1(&address, &data, now);
                }
            }
            now += 10.0;
        }
    }

    #[test]
    fn a_lost_mixer_block_is_reported_failed_and_cleared_on_reload() {
        let lost = params::SYSTEM_MASTER_LEVEL;
        let mut dev = DeviceState::new(0x10);
        dev.load_mixer();
        serve_but(&mut dev, &HashMap::new(), 60_000.0, &[lost]);
        assert_eq!(dev.mixer_failed_blocks(), &[MixerBlock::MasterLevel]);
        assert!(!dev.mixer_loading());

        // A fresh load starts over: the old failure no longer shows.
        let memory = HashMap::from([(lost, vec![90])]);
        dev.load_mixer();
        assert!(dev.mixer_failed_blocks().is_empty());
        serve_but(&mut dev, &memory, 60_000.0, &[]);
        assert!(dev.mixer_failed_blocks().is_empty());
        assert_eq!(dev.state().master_level, 90);
    }

    #[test]
    fn a_lost_part_dump_reports_the_kit_comp_eq_block_failed() {
        // The Comp+EQ common dump names part 10, whose own dump is lost:
        // the kit Comp+EQ read can't be built, so it is reported too.
        let memory = HashMap::from([(params::DRUM_COMP_EQ_SWITCH, vec![1, 9, 1, 2, 3, 4, 5, 6])]);
        let mut dev = DeviceState::new(0x10);
        dev.load_mixer();
        serve_but(
            &mut dev,
            &memory,
            60_000.0,
            &[params::part_address(9, part::RECEIVE_CHANNEL)],
        );
        let failed = dev.mixer_failed_blocks();
        assert!(
            failed.contains(&MixerBlock::CompEq { part: 9, msb: 0 }),
            "the kit Comp+EQ block is failed, not silently skipped: {failed:?}"
        );
        assert!(failed.contains(&MixerBlock::Part(9)));
    }

    #[test]
    fn changing_to_a_non_kit_tone_queues_no_comp_eq_read() {
        let kit = params::comp_eq_block_address_for_bank(9, 88).unwrap();
        let memory = HashMap::from([
            (params::SYSTEM_MASTER_LEVEL, vec![90]),
            (params::STUDIO_SET_NAME, b"My Set          ".to_vec()),
            (
                params::part_address(9, part::RECEIVE_CHANNEL),
                part_dump(88, 64, 0, 100),
            ),
            (params::DRUM_COMP_EQ_SWITCH, vec![1, 9, 1, 2, 3, 4, 5, 6]),
            (kit, vec![0; params::COMP_EQ_BLOCK_SIZE.value() as usize]),
        ]);
        let mut dev = DeviceState::new(0x10);
        dev.load_mixer();
        serve(&mut dev, &memory, 10_000.0);
        assert!(dev.mixer_failed_blocks().is_empty());

        // Part 10 leaves the drum kit banks: no Comp+EQ read exists to
        // queue, and none is reported failed. (The new tone's name and
        // category reads go unanswered and fail, as they should.)
        dev.change_part_tone(9, 87, 0, 3);
        let sent = drain_until(&mut dev, 10_000.0, 20_000.0);
        assert!(!sent.contains(&sysex::build_rq1(0x10, &kit, &params::COMP_EQ_BLOCK_SIZE)));
        assert!(
            !dev.mixer_failed_blocks()
                .iter()
                .any(|b| matches!(b, MixerBlock::CompEq { .. })),
            "no Comp+EQ read was queued, so none fails: {:?}",
            dev.mixer_failed_blocks()
        );
    }

    #[test]
    fn load_mixer_again_restarts_the_read() {
        let mut dev = DeviceState::new(0x10);
        dev.load_mixer();
        dev.load_mixer();
        let first = drain_until(&mut dev, 0.0, 1_000.0);
        let mut fresh = DeviceState::new(0x10);
        fresh.load_mixer();
        assert_eq!(first, drain_until(&mut fresh, 0.0, 1_000.0));
    }

    #[test]
    fn a_tone_change_during_a_load_reads_the_part_after_the_change() {
        let mut dev = DeviceState::new(0x10);
        dev.load_mixer();
        dev.change_part_tone(3, 87, 0, 3);
        let sent = drain_until(&mut dev, 0.0, 10_000.0);
        let dump = params::part_address(3, part::RECEIVE_CHANNEL);
        let dump = sysex::build_rq1(0x10, &dump, &params::PART_MIXER_SIZE);
        let pc = sysex::build_dt1(
            0x10,
            &params::part_address(3, part::TONE_BANK_MSB),
            &[87, 0, 3],
        );
        let at = |m: &Vec<u8>| sent.iter().position(|s| s == m).unwrap();
        assert!(at(&dump) > at(&pc), "the dump shows the new tone");
    }

    #[test]
    fn change_part_tone_reads_the_new_tone_name() {
        let name = params::tone_name_address(0, ToneType::PcmSynth);
        let memory = HashMap::from([(name, b"User Bass   ".to_vec())]);
        let mut dev = DeviceState::new(0x10);
        dev.change_part_tone(0, 87, 0, 3);
        assert!(serve(&mut dev, &memory, 1_000.0).contains(&name));
        assert_eq!(dev.state().parts[0].tone_name, "User Bass");
        assert!(!dev.mixer_loading(), "a tone read alone isn't a mixer load");
    }

    #[test]
    fn change_part_tone_reads_the_new_tones_mfx_type() {
        let mfx = crate::mfx::mfx_address(0, ToneType::SnAcoustic, 0);
        let memory = HashMap::from([(mfx, vec![12])]);
        let mut dev = DeviceState::new(0x10);
        dev.note_mfx_type(0, 5);
        dev.change_part_tone(0, 89, 0, 3);
        assert_eq!(
            dev.state().parts[0].mfx_type,
            None,
            "the old tone's is gone"
        );
        assert!(serve(&mut dev, &memory, 1_000.0).contains(&mfx));
        assert_eq!(dev.state().parts[0].mfx_type, Some(12));
    }

    #[test]
    fn a_gm2_tone_has_no_mfx_type_read() {
        // The device doesn't answer reads of a GM2 or ExPCM Temporary Tone.
        let mut dev = DeviceState::new(0x10);
        dev.change_part_tone(0, 121, 0, 3);
        let read = serve(&mut dev, &HashMap::new(), 1_000.0);
        let mfx = crate::mfx::mfx_address(0, ToneType::PcmSynth, 0);
        assert!(!read.contains(&mfx));
        assert!(dev.mixer_failed_blocks().is_empty());
    }

    #[test]
    fn next_deadline_follows_the_throttle() {
        let mut dev = DeviceState::new(0x10);
        assert_eq!(dev.next_deadline(), None);
        dev.set_part_level(0, 100);
        dev.set_part_level(1, 100);
        assert!(dev.next_deadline().unwrap() <= 0.0, "the first send is due");
        assert!(dev.drain(10.0).is_some());
        assert_eq!(dev.next_deadline(), Some(10.0 + THROTTLE_MS));
        assert!(dev.drain(10.0 + THROTTLE_MS).is_some());
        assert_eq!(dev.next_deadline(), None);
    }

    #[test]
    fn next_deadline_covers_a_lost_sns_reply() {
        let mut dev = loading_sns(3);
        drain_until(&mut dev, 0.0, 200.0);
        // All requests are out; the first expires REPLY_TIMEOUT_MS after it left.
        let due = dev.next_deadline().unwrap();
        assert_eq!(due, REPLY_TIMEOUT_MS);
        assert!(!dev.has_pending());
        // Driving only to the deadline sends the first request again.
        let resent = dev.drain(due).expect("the expired read is sent again");
        assert_eq!(resent[..7], [0xF0, 0x41, 0x10, 0x00, 0x00, 0x64, 0x11]);
    }

    #[test]
    fn next_deadline_drives_an_expansion_load() {
        let mut dev = DeviceState::new(0x10);
        let current = ExpansionSlots::from_values(&[0x03, 0x05, 0x07, 0x08]).unwrap();
        dev.set_expansion_slots(current);
        dev.start_expansion_load(current.with(0, None)).unwrap();
        assert!(dev.next_deadline().unwrap() <= 0.0, "the request is due");
        assert!(matches!(
            dev.next_load_action(0.0),
            Some(LoadAction::Send(_))
        ));
        // Awaiting the ack: next is the timeout.
        let timeout = dev.next_deadline().unwrap();
        assert!(timeout > 1_000.0);
        let started = Address::new(0x0F, 0x00, 0x30, 0x01);
        assert!(dev.handle_expansion_dt1(&started, &[0; 4], 100.0));
        // Polling: the next poll comes before the timeout.
        assert!(dev.next_deadline().unwrap() < timeout);
        let at = dev.next_deadline().unwrap();
        assert!(matches!(
            dev.next_load_action(at),
            Some(LoadAction::Poll(_))
        ));
        // The timeout ends the load and releases the queue.
        let end = dev.next_deadline().unwrap();
        assert!(matches!(
            dev.next_load_action(end + 100_000.0),
            Some(LoadAction::Done(LoadOutcome::TimedOut))
        ));
        assert_eq!(dev.next_deadline(), None);
    }

    #[test]
    fn send_raw_first_goes_out_first_and_is_paced() {
        let mut dev = DeviceState::new(0x10);
        dev.set_part_level(0, 100);
        dev.send_raw_first("first", vec![0xF0, 0x7E, 0xF7]);
        assert_eq!(dev.drain(0.0), Some(vec![0xF0, 0x7E, 0xF7]));
        assert_eq!(dev.drain(THROTTLE_MS - 1.0), None, "its send time counts");
        assert!(dev.drain(THROTTLE_MS).is_some());
    }

    /// A mixer load whose first `sent` messages have left, at 0, 100, …
    /// ms; returns the time the next message may leave.
    fn mid_load(dev: &mut DeviceState, sent: usize) -> f64 {
        dev.load_mixer();
        for i in 0..sent {
            assert!(dev.drain(i as f64 * 100.0).is_some());
        }
        sent as f64 * 100.0
    }

    /// The addresses `dev` sends from `now` on, as ("rq1" | "dt1",
    /// address), answering no read.
    fn sent_from(dev: &mut DeviceState, mut now: f64) -> Vec<(&'static str, Address)> {
        let mut sent = Vec::new();
        while let Some(msg) = dev.drain(now) {
            if let Some(rq1) = sysex::parse_rq1(&msg) {
                sent.push(("rq1", rq1.address));
            } else if let Ok(dt1) = sysex::parse_dt1(&msg) {
                sent.push(("dt1", dt1.address));
            }
            now += 100.0;
        }
        sent
    }

    #[test]
    fn an_edit_made_during_the_mixer_load_is_sent_next() {
        let mut dev = DeviceState::new(0x10);
        let mut now = mid_load(&mut dev, 5);
        let reads: Vec<_> = dev.queue.iter().map(|m| m.bytes.clone()).collect();
        dev.set_part_level(12, 99);
        let mut sent = Vec::new();
        for _ in 0..=reads.len() {
            sent.extend(dev.drain(now));
            now += 100.0;
        }
        let edit = sysex::parse_dt1(&sent[0]).expect("the edit is sent next");
        assert_eq!(edit.address, params::part_address(12, part::LEVEL));
        assert_eq!(sent[1..], reads, "then every read, in order");
    }

    #[test]
    fn a_queued_read_of_the_edited_block_is_sent_after_the_edit() {
        let dump = params::part_address(3, part::RECEIVE_CHANNEL);
        let mut dev = DeviceState::new(0x10);
        // The Studio Set reads and Parts 1 to 3's dumps have left.
        let now = mid_load(&mut dev, 7);
        dev.set_part_level(3, 99);
        let sent = sent_from(&mut dev, now);
        let edit = (sent.iter()).position(|m| *m == ("dt1", params::part_address(3, part::LEVEL)));
        let read = sent.iter().position(|m| *m == ("rq1", dump));
        let (edit, read) = (
            edit.expect("the edit is sent"),
            read.expect("the read is sent"),
        );
        assert!(edit < read, "the edit is sent before the read: {sent:?}");
    }

    #[test]
    fn a_reply_to_a_read_sent_before_an_edit_keeps_the_edit() {
        let dump = params::part_address(3, part::RECEIVE_CHANNEL);
        for edit_sent in [true, false] {
            let mut dev = DeviceState::new(0x10);
            // Part 4's dump is the 8th read.
            let mut now = mid_load(&mut dev, 8);
            dev.set_part_level(3, 99);
            if edit_sent {
                assert!(sysex::parse_dt1(&dev.drain(now).unwrap()).is_ok());
                now += 100.0;
            }
            // The device answers in order: the read left before the edit.
            assert!(dev.handle_dt1(&dump, &part_dump(87, 0, 5, 77), now));
            let p = &dev.state().parts[3];
            assert_eq!(p.level, 99, "the edit stays (edit sent: {edit_sent})");
            assert_eq!((p.tone_bank_msb, p.tone_pc), (87, 5), "the rest is taken");
            assert!(
                !(dev.mixer_reads.iter()).any(|r| r.block == MixerBlock::Part(3)),
                "the read is done"
            );
        }
    }

    #[test]
    fn a_tracked_block_reply_is_the_block_with_the_edit_kept() {
        // A mixer load's block.
        let dump = params::part_address(3, part::RECEIVE_CHANNEL);
        let mut dev = DeviceState::new(0x10);
        // Part 4's dump is the 8th read.
        let now = mid_load(&mut dev, 8);
        dev.set_part_level(3, 99);
        // The edit leaves; the device answers the read with the value from
        // before it.
        assert!(sysex::parse_dt1(&dev.drain(now).unwrap()).is_ok());
        let kept = dev
            .tracked_block_reply(&dump, &part_dump(87, 0, 5, 77))
            .expect("the dump's reply");
        assert_eq!(kept[0x09], 99, "the edit over the device's older byte");
        assert_eq!(kept[0x06], 87, "the rest is the device's");
        // Short of the block the read asked for: no tracked reply.
        assert_eq!(
            dev.tracked_block_reply(&dump, &part_dump(87, 0, 5, 77)[..9]),
            None
        );

        // An SN Synth tone's block.
        let mut dev = loading_sns(3);
        let common = SnsBlock::Common.address(3);
        assert!(sysex::parse_rq1(&dev.drain(0.0).unwrap()).is_some());
        dev.set_sns_common_param(3, SnsCommonField::ToneLevel, 88);
        assert!(sysex::parse_dt1(&dev.drain(100.0).unwrap()).is_ok());
        let at = usize::from(SnsCommonField::ToneLevel as u8);
        let mut data = vec![0u8; SnsBlock::Common.size().value() as usize];
        data[at] = 70;
        let kept = dev
            .tracked_block_reply(&common, &data)
            .expect("the Common block's reply");
        assert_eq!(kept[at], 88, "the edit over the device's older byte");
    }

    #[test]
    fn an_edit_made_while_a_select_is_queued_stays_after_it() {
        let mut dev = DeviceState::new(0x10);
        let now = mid_load(&mut dev, 5);
        dev.change_part_tone(1, 87, 0, 5);
        dev.set_part_level(1, 99);
        let sent = sent_from(&mut dev, now);
        let select = ("dt1", params::part_address(1, part::TONE_BANK_MSB));
        let edit = ("dt1", params::part_address(1, part::LEVEL));
        assert_eq!(
            sent[..2],
            [select, edit],
            "both ahead of the reads, in order"
        );
    }
}
