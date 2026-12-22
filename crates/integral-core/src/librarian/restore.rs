//! Restoring a [`Backup`]: every User slot goes back where it came from.
//!
//! [`BackupRestore`] does no I/O: the host drives it as it drives
//! [`PackImport`], whose batch store it runs. Every slot is DT1'd straight
//! to its own User address, then one write request commits them all. Unlike
//! an import, it fills no Free slot: it overwrites all of User memory.
//!
//! System Common is sent only on request, and last, so a restore that stops
//! early never changes it. No SysEx saves it: it lasts until power-off. The
//! Expansion slots are never changed; [`plan_restore`] warns when they differ.
//!
//! There is no resume. A restore that stops before its commit leaves the
//! slots sent so far in RAM: restoring again overwrites them, and a power
//! cycle discards them.

use std::fmt;

use thiserror::Error;

use super::backup::{Backup, slot_count};
use super::import::{EntryStatus, ImportAction, ImportError, PackImport};
use super::plan::{Origin, plan_import};
use crate::address::{Address, SYSTEM_COMMON};
use crate::expansion_slots::{ExpansionSlots, SLOT_NAMES};
use crate::svd::{ChunkType, SOUND_CHUNKS};
use crate::sysex;
use crate::system::VOLATILE_NOTICE;

/// How many User slots of one type a restore overwrites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct RestoreCount {
    /// The type.
    pub kind: ChunkType,
    /// Its slots in the backup.
    pub slots: usize,
}

/// The backup was made with other Expansion slots than the loaded ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpansionsDiffer {
    /// The backup's Expansion slots.
    pub backup: ExpansionSlots,
    /// The device's.
    pub loaded: ExpansionSlots,
}

impl fmt::Display for ExpansionsDiffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let list = |slots: &ExpansionSlots| {
            let slots = SLOT_NAMES.iter().zip(slots.0);
            slots
                .map(|(name, e)| format!("{name} {}", e.map_or("OFF", |e| e.name)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        write!(
            f,
            "the backup was made with other Expansions ({}) than the loaded ones ({}): \
             tones of an Expansion that is not loaded play silence",
            list(&self.backup),
            list(&self.loaded)
        )
    }
}

/// What a restore will do, to show before it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePlan {
    /// The slots of each type, in [`SOUND_CHUNKS`] order.
    pub counts: Vec<RestoreCount>,
    /// Set when the Expansion slots differ.
    pub warning: Option<ExpansionsDiffer>,
}

/// Plan restoring `backup`. `loaded` holds the loaded Expansions, or `None`
/// when unknown: there is no warning then.
pub fn plan_restore(backup: &Backup, loaded: Option<&ExpansionSlots>) -> RestorePlan {
    RestorePlan {
        counts: SOUND_CHUNKS
            .into_iter()
            .map(|kind| RestoreCount {
                kind,
                slots: backup.pack.of_kind(kind).count(),
            })
            .collect(),
        warning: loaded
            .filter(|&&loaded| loaded != backup.expansion_slots)
            .map(|&loaded| ExpansionsDiffer {
                backup: backup.expansion_slots,
                loaded,
            }),
    }
}

/// Why a restore can't start, or stopped early.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RestoreError {
    /// The backup doesn't hold every User slot of this type, in slot order.
    #[error("the backup doesn't hold every {0} User slot")]
    Incomplete(ChunkType),
    /// A block of the Temporary areas the commit borrows didn't arrive.
    #[error("no complete reply for the block at {0}: nothing was sent or committed")]
    Snapshot(Address),
    /// The host cancelled before any slot was sent.
    #[error("restore cancelled: nothing was sent or committed")]
    Cancelled,
    /// The host cancelled once this many slots were sent.
    #[error(
        "restore cancelled: nothing was committed, but {0} slots are changed in RAM. Run the \
         restore again, or power-cycle the device to discard them (the next store commits them)"
    )]
    Interrupted(usize),
    /// None of this many write requests was confirmed.
    #[error(
        "the commit was not confirmed: the device answered none of {0} write requests. Run the \
         restore again, or power-cycle the device to discard the slots changed in RAM (the next \
         store commits them)"
    )]
    NotConfirmed(u32),
    /// The batch store refused the restore.
    #[error(transparent)]
    Store(ImportError),
}

/// What a restore did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    /// Why it stopped early, if it did. Otherwise every slot is committed.
    pub error: Option<RestoreError>,
    /// Whether System Common was sent.
    pub system_common: bool,
}

impl RestoreReport {
    /// [`VOLATILE_NOTICE`], if System Common was sent.
    pub fn notice(&self) -> Option<&'static str> {
        self.system_common.then_some(VOLATILE_NOTICE)
    }
}

/// What the host should do next.
#[derive(Debug, Clone, PartialEq)]
pub enum RestoreAction {
    /// Send this message; nothing comes back.
    Send(Vec<u8>),
    /// Send this RQ1 and feed its DT1 replies to [`BackupRestore::on_read`].
    Read(Vec<u8>),
    /// Nothing to send: feed DT1s, or call [`BackupRestore::on_timeout`]
    /// once the reply timeout elapses.
    Wait,
    /// Feed DT1s to [`BackupRestore::on_write_reply`] until it returns
    /// `true`, or call [`BackupRestore::on_timeout`] after `timeout_ms`.
    AwaitWrite {
        /// How long to wait for "write finished", in ms.
        timeout_ms: f64,
    },
    /// The restore is over; refresh mixer state, and System Common if it
    /// was sent.
    Done(RestoreReport),
}

/// How many User slots of one type are sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct RestoreProgress {
    /// The type.
    pub kind: ChunkType,
    /// Slots sent so far, the one being sent included. None is committed
    /// before the restore is done.
    pub sent: usize,
    /// Slots to send.
    pub total: usize,
}

/// Writes a [`Backup`] back to the device. Pure: the host does the I/O.
pub struct BackupRestore {
    /// The batch store of every slot.
    import: PackImport,
    /// Each entry's type, indexed like the import's statuses.
    kinds: Vec<ChunkType>,
    /// The System Common DT1 still to send, if the caller opted in.
    system_common: Option<Vec<u8>>,
    system_common_sent: bool,
}

impl BackupRestore {
    /// Prepare restoring `backup`, borrowing Part `part` (0-indexed; the
    /// selected Part) for the commit. System Common is sent only with
    /// `system_common`.
    pub fn new(
        device_id: u8,
        backup: &Backup,
        part: u8,
        system_common: bool,
    ) -> Result<Self, RestoreError> {
        let pack = &backup.pack;
        for kind in SOUND_CHUNKS {
            if !pack
                .of_kind(kind)
                .map(|e| e.slot())
                .eq((0..slot_count(kind)).map(Some))
            {
                return Err(RestoreError::Incomplete(kind));
            }
        }
        // Every slot is there, so a Part's Pack position is its User slot
        // and the store relinks each Part to the tone it already plays.
        let mut plan = plan_import(pack, Origin::Backup, &[], None);
        for (i, slot) in pack.entries.iter().map(|e| e.slot()).enumerate() {
            let slot = slot.expect("checked above");
            plan.assign(i, slot).expect("checked above");
        }
        Ok(Self {
            import: PackImport::new(device_id, pack, &plan, part, false)
                .map_err(RestoreError::Store)?,
            kinds: pack.entries.iter().map(|e| e.kind()).collect(),
            system_common: system_common
                .then(|| sysex::build_dt1(device_id, &SYSTEM_COMMON, &backup.system_common)),
            system_common_sent: false,
        })
    }

    /// How far each type's slots are, in [`SOUND_CHUNKS`] order. Tones are
    /// sent before Studio Sets.
    pub fn progress(&self) -> Vec<RestoreProgress> {
        SOUND_CHUNKS
            .into_iter()
            .map(|kind| {
                let statuses = self.kinds.iter().zip(self.import.progress());
                let of_kind = statuses.filter(|&(&k, _)| k == kind);
                let (mut sent, mut total) = (0, 0);
                for (_, status) in of_kind {
                    total += 1;
                    sent += usize::from(*status != EntryStatus::Pending);
                }
                RestoreProgress { kind, sent, total }
            })
            .collect()
    }

    /// Stop without committing, once the slot being sent is whole. Once the
    /// commit started, there is nothing left to cancel.
    pub fn cancel(&mut self) {
        self.import.cancel_uncommitted();
    }

    /// The next step.
    pub fn next_action(&mut self) -> RestoreAction {
        match self.import.next_action() {
            ImportAction::Send(msg) => RestoreAction::Send(msg),
            ImportAction::Read(rq1) => RestoreAction::Read(rq1),
            ImportAction::Wait => RestoreAction::Wait,
            ImportAction::AwaitWrite { timeout_ms } => RestoreAction::AwaitWrite { timeout_ms },
            ImportAction::Done(report) => {
                if report.error.is_none()
                    && let Some(msg) = self.system_common.take()
                {
                    self.system_common_sent = true;
                    return RestoreAction::Send(msg);
                }
                let sent = report
                    .statuses
                    .iter()
                    .filter(|&&s| s != EntryStatus::Pending)
                    .count();
                RestoreAction::Done(RestoreReport {
                    error: report.error.map(|e| match e {
                        ImportError::Snapshot(address) => RestoreError::Snapshot(address),
                        ImportError::Cancelled if sent == 0 => RestoreError::Cancelled,
                        ImportError::Cancelled => RestoreError::Interrupted(sent),
                        ImportError::NotCommitted(tries) => RestoreError::NotConfirmed(tries),
                        e => RestoreError::Store(e),
                    }),
                    system_common: self.system_common_sent,
                })
            }
        }
    }

    /// Feed an incoming DT1. Returns `true` if it belonged to the read in
    /// flight.
    pub fn on_read(&mut self, address: &Address, data: &[u8]) -> bool {
        self.import.on_read(address, data)
    }

    /// Feed an incoming DT1 while awaiting the commit. Returns `true` if it
    /// was the awaited "write finished".
    pub fn on_write_reply(&mut self, address: &Address, data: &[u8]) -> bool {
        self.import.on_write_reply(address, data)
    }

    /// The host's timeout elapsed: fail the read in flight, or send the
    /// unconfirmed write request again, up to [`COMMIT_TRIES`] times. After
    /// a confirmed commit, stop waiting for its later tries.
    ///
    /// [`COMMIT_TRIES`]: super::import::COMMIT_TRIES
    pub fn on_timeout(&mut self) {
        self.import.on_timeout();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::address::DataSize;
    use crate::librarian::import::COMMIT_TRIES;
    use crate::librarian::pack::{Pack, PackEntry, ToneRef, user_memory};
    use crate::system::SYSTEM_COMMON_LEN;
    use crate::user_write::WRITE_FINISHED_ADDR;

    const PART: u8 = 2;

    /// Every User slot, its bytes repeating its address so each one differs.
    /// Part 1 of each Studio Set plays a User tone past the first bank.
    fn backup() -> Backup {
        let mut entries = Vec::new();
        for kind in SOUND_CHUNKS {
            let memory = user_memory(kind).unwrap();
            for slot in 0..memory.slot_count {
                let blocks = memory
                    .blocks(memory.user_address(slot).unwrap())
                    .map(|(a, size)| fill(a, size.value() as usize))
                    .collect();
                let mut entry = PackEntry::new(kind, Some(slot), blocks).unwrap();
                if kind == ChunkType::StudioSet {
                    let tone = ToneRef::Pack {
                        kind: ChunkType::SnSynthTone,
                        index: 200 + slot,
                    };
                    entry.set_tone_ref(0, tone).unwrap();
                }
                entries.push(entry);
            }
        }
        Backup {
            pack: Pack { entries },
            system_common: [0x05; SYSTEM_COMMON_LEN],
            expansion_slots: slots([0x03, 0x05, 0x07, 0x08]),
        }
    }

    fn fill(address: Address, len: usize) -> Vec<u8> {
        address.0.into_iter().cycle().take(len).collect()
    }

    fn slots(values: [u8; 4]) -> ExpansionSlots {
        ExpansionSlots::from_values(&values).unwrap()
    }

    /// The DT1s of every slot: tones, then Studio Sets, in slot order.
    fn expected(backup: &Backup) -> Vec<Vec<u8>> {
        let (sets, tones): (Vec<_>, Vec<_>) = backup
            .pack
            .entries
            .iter()
            .partition(|e| e.kind() == ChunkType::StudioSet);
        tones
            .into_iter()
            .chain(sets)
            .flat_map(|e| {
                let memory = user_memory(e.kind()).unwrap();
                memory
                    .blocks(memory.user_address(e.slot().unwrap()).unwrap())
                    .zip(e.blocks())
                    .map(|((a, _), data)| sysex::build_dt1(0x11, &a, data))
            })
            .collect()
    }

    /// Canned replies. The first `unanswered` write requests get none.
    #[derive(Default)]
    struct Device {
        unanswered: u32,
        dt1s: Vec<Vec<u8>>,
        writes: Vec<Vec<u8>>,
    }

    impl Device {
        /// One action; the report once done.
        fn step(&mut self, restore: &mut BackupRestore) -> Option<RestoreReport> {
            match restore.next_action() {
                RestoreAction::Read(rq1) => {
                    let address = Address::new(rq1[7], rq1[8], rq1[9], rq1[10]);
                    let size = DataSize::new(rq1[11], rq1[12], rq1[13], rq1[14]);
                    let data = vec![0; size.value() as usize];
                    assert!(restore.on_read(&address, &data));
                }
                RestoreAction::Send(msg) if msg[6] == 0x11 => self.writes.push(msg),
                RestoreAction::Send(msg) => self.dt1s.push(msg),
                RestoreAction::Wait => panic!("every request was answered"),
                RestoreAction::AwaitWrite { .. } if self.unanswered > 0 => {
                    self.unanswered -= 1;
                    restore.on_timeout();
                }
                RestoreAction::AwaitWrite { .. } => {
                    let write = self.writes.last().unwrap();
                    let reply = [0, 0, 0, write[11], write[12], write[13], write[14]];
                    assert!(restore.on_write_reply(&WRITE_FINISHED_ADDR, &reply));
                }
                RestoreAction::Done(report) => return Some(report),
            }
            None
        }

        fn run(&mut self, restore: &mut BackupRestore) -> RestoreReport {
            loop {
                if let Some(report) = self.step(restore) {
                    return report;
                }
            }
        }

        fn sent_system_common(&self) -> bool {
            self.dt1s.iter().any(|m| m[7..11] == SYSTEM_COMMON.0)
        }
    }

    fn restore(backup: &Backup, system_common: bool) -> BackupRestore {
        BackupRestore::new(0x11, backup, PART, system_common).unwrap()
    }

    #[test]
    fn writes_every_slot_home_in_order_then_commits_once() {
        let backup = backup();
        let mut session = restore(&backup, false);
        let mut device = Device::default();
        let report = device.run(&mut session);

        assert_eq!(report.error, None);
        assert_eq!(report.notice(), None);
        let expected = expected(&backup);
        assert!(device.dt1s[..expected.len()] == expected);
        assert_eq!(device.writes.len(), 1);
        assert!(!device.sent_system_common());
        assert!(session.progress().iter().all(|p| p.sent == p.total));
    }

    #[test]
    fn an_unanswered_write_request_is_sent_again() {
        let mut device = Device {
            unanswered: 1,
            ..Device::default()
        };
        let report = device.run(&mut restore(&backup(), false));
        assert_eq!(report.error, None);
        assert_eq!(device.writes.len(), 2);
        assert_eq!(device.writes[0], device.writes[1]);
    }

    #[test]
    fn system_common_goes_last_when_opted_in() {
        let backup = backup();
        let mut device = Device::default();
        let report = device.run(&mut restore(&backup, true));
        assert_eq!(report.notice(), Some(VOLATILE_NOTICE));
        let system = sysex::build_dt1(0x11, &SYSTEM_COMMON, &backup.system_common);
        assert_eq!(device.dt1s.last(), Some(&system));
        assert_eq!(device.dt1s.iter().filter(|m| **m == system).count(), 1);
    }

    #[test]
    fn an_unconfirmed_commit_says_so_and_leaves_system_common() {
        let mut device = Device {
            unanswered: COMMIT_TRIES,
            ..Device::default()
        };
        let report = device.run(&mut restore(&backup(), true));
        assert_eq!(report.error, Some(RestoreError::NotConfirmed(COMMIT_TRIES)));
        assert_eq!(report.notice(), None);
        assert!(!device.sent_system_common());
    }

    /// The slot being sent is finished, nothing is committed, and nothing
    /// else is sent.
    #[test]
    fn cancel_midway_reports_not_committed() {
        let backup = backup();
        let mut session = restore(&backup, true);
        let mut device = Device::default();
        let memory = user_memory(ChunkType::PcmSynthTone).unwrap();
        let blocks = memory.blocks(memory.user_address(0).unwrap()).count();
        while device.dt1s.len() <= blocks {
            assert!(device.step(&mut session).is_none());
        }
        session.cancel();
        let report = device.run(&mut session);

        assert_eq!(report.error, Some(RestoreError::Interrupted(2)));
        let message = report.error.unwrap().to_string();
        assert!(message.contains("nothing was committed"), "{message}");
        assert!(device.writes.is_empty());
        assert!(device.dt1s == expected(&backup)[..2 * blocks]);
    }

    #[test]
    fn cancel_before_the_first_slot_sends_nothing() {
        let mut session = restore(&backup(), true);
        let mut device = Device::default();
        device.step(&mut session);
        session.cancel();
        assert_eq!(
            device.run(&mut session).error,
            Some(RestoreError::Cancelled)
        );
        assert!(device.dt1s.is_empty() && device.writes.is_empty());
    }

    #[test]
    fn cancel_while_committing_changes_nothing() {
        let mut session = restore(&backup(), false);
        let mut device = Device::default();
        while device.writes.is_empty() {
            device.step(&mut session);
        }
        session.cancel();
        assert_eq!(device.run(&mut session).error, None);
    }

    #[test]
    fn a_dead_device_fails_before_anything_is_sent() {
        let mut session = restore(&backup(), true);
        assert!(matches!(session.next_action(), RestoreAction::Read(_)));
        session.on_timeout();
        let RestoreAction::Done(report) = session.next_action() else {
            panic!("the snapshot failed");
        };
        assert!(matches!(report.error, Some(RestoreError::Snapshot(_))));
    }

    #[test]
    fn rejects_a_backup_with_a_missing_slot() {
        let mut backup = backup();
        backup.pack.entries.pop();
        assert_eq!(
            BackupRestore::new(0x11, &backup, PART, false).err(),
            Some(RestoreError::Incomplete(ChunkType::SnDrumKit))
        );
    }

    #[test]
    fn plan_counts_slots_and_warns_when_expansions_differ() {
        let backup = backup();
        let same = plan_restore(&backup, Some(&backup.expansion_slots));
        let counts: Vec<_> = same.counts.iter().map(|c| c.slots).collect();
        assert_eq!(counts, [64, 256, 32, 512, 256, 64]);
        assert_eq!(same.warning, None);
        assert_eq!(plan_restore(&backup, None).warning, None);

        let other = slots([0x03, 0x05, 0x07, 0x00]);
        let message = plan_restore(&backup, Some(&other))
            .warning
            .unwrap()
            .to_string();
        assert!(message.contains("D SRX-08"), "{message}");
        assert!(message.contains("D OFF"), "{message}");
    }
}
