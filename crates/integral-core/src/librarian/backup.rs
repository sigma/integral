//! Reading the whole User memory from the device into a [`Backup`].
//!
//! [`DeviceBackup`] does no I/O: the host sends each RQ1 that
//! [`DeviceBackup::next_action`] asks for through `DeviceState`'s throttled
//! queue, feeds every DT1 back through [`DeviceBackup::on_read`], and calls
//! [`DeviceBackup::on_timeout`] when its reply timeout elapses. User slots
//! are read directly, which is silent: nothing is loaded into a Temporary
//! area (`docs/midi/99-undocumented.md` §2).
//!
//! The Expansion slots and System Common are read first, so that a device
//! that doesn't answer them fails the backup at once, not after minutes of
//! slots.

use core::fmt;

use thiserror::Error;

use super::export::ExportSource;
use super::pack::{Pack, PackEntry, user_memory};
use super::reader::{BlockData, BlockReader};
use crate::address::{Address, DataSize, SYSTEM_COMMON};
use crate::device::MAX_RETRIES;
use crate::expansion_slots::{self, ExpansionSlots, SLOT_COUNT, SLOT_READ_ADDR, SlotsError};
use crate::svd::{ChunkType, SOUND_CHUNKS};
use crate::system::{SYSTEM_COMMON_LEN, SYSTEM_COMMON_SIZE};

/// Everything a full backup holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backup {
    /// Every User slot, INIT ones included: the types in [`SOUND_CHUNKS`]
    /// order, each in slot order. Part references to User tones are slots,
    /// which here are also Pack positions.
    pub pack: Pack,
    /// System Common, as read.
    pub system_common: [u8; SYSTEM_COMMON_LEN],
    /// The loaded Expansions.
    pub expansion_slots: ExpansionSlots,
}

/// One thing a backup reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupItem {
    /// The four Expansion slots.
    ExpansionSlots,
    /// System Common.
    SystemCommon,
    /// User slot `slot` (0-indexed) of type `kind`.
    Slot {
        /// The type.
        kind: ChunkType,
        /// The User slot, 0-indexed.
        slot: u16,
    },
}

impl BackupItem {
    fn blocks(self) -> Vec<(Address, DataSize)> {
        match self {
            Self::ExpansionSlots => {
                vec![(SLOT_READ_ADDR, DataSize::new(0, 0, 0, SLOT_COUNT as u8))]
            }
            Self::SystemCommon => vec![(SYSTEM_COMMON, SYSTEM_COMMON_SIZE)],
            Self::Slot { kind, slot } => ExportSource::User { kind, slot }
                .blocks()
                .expect("slots come from the type's User memory spec"),
        }
    }
}

impl fmt::Display for BackupItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::ExpansionSlots => f.write_str("Expansion slots"),
            Self::SystemCommon => f.write_str("System Common"),
            Self::Slot { kind, slot } => ExportSource::User { kind, slot }.fmt(f),
        }
    }
}

/// Why a backup did not finish.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BackupError {
    /// A block got no whole reply, however many times it was requested.
    #[error("{item}: no complete reply for the block at {address}")]
    Timeout {
        /// What was being read.
        item: BackupItem,
        /// Start of the block.
        address: Address,
    },
    /// The Expansion slot reply names no known Expansion.
    #[error(transparent)]
    ExpansionSlots(#[from] SlotsError),
    /// The host cancelled the backup.
    #[error("backup cancelled")]
    Cancelled,
}

/// What the host should do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupAction {
    /// Send this RQ1 and feed its DT1 replies to [`DeviceBackup::on_read`].
    Read(Vec<u8>),
    /// Nothing to send: feed DT1s, or call [`DeviceBackup::on_timeout`] once
    /// the reply timeout elapses.
    Wait,
    /// The backup is over.
    Done(Result<Backup, BackupError>),
}

/// How many User slots of one type are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct BackupProgress {
    /// The type.
    pub kind: ChunkType,
    /// Slots read so far.
    pub read: usize,
    /// Slots the device has.
    pub total: usize,
}

/// Reads a [`Backup`]. Pure: the host does the I/O.
pub struct DeviceBackup {
    device_id: u8,
    items: std::vec::IntoIter<BackupItem>,
    current: Option<(BackupItem, BlockReader)>,
    /// What is read so far.
    backup: Backup,
    outcome: Option<Result<Backup, BackupError>>,
}

impl DeviceBackup {
    /// Prepare a full backup.
    pub fn new(device_id: u8) -> Self {
        let slots = SOUND_CHUNKS.into_iter().flat_map(|kind| {
            (0..slot_count(kind)).map(move |slot| BackupItem::Slot { kind, slot })
        });
        let items: Vec<_> = [BackupItem::ExpansionSlots, BackupItem::SystemCommon]
            .into_iter()
            .chain(slots)
            .collect();
        Self {
            device_id,
            items: items.into_iter(),
            current: None,
            backup: Backup {
                pack: Pack::default(),
                system_common: [0; SYSTEM_COMMON_LEN],
                expansion_slots: ExpansionSlots::default(),
            },
            outcome: None,
        }
    }

    /// How far each type's slots are, in reading order.
    pub fn progress(&self) -> Vec<BackupProgress> {
        SOUND_CHUNKS
            .into_iter()
            .map(|kind| BackupProgress {
                kind,
                read: self.backup.pack.of_kind(kind).count(),
                total: slot_count(kind).into(),
            })
            .collect()
    }

    /// Stop the backup. Reads borrow no Temporary area, so nothing needs
    /// restoring; late replies are ignored.
    pub fn cancel(&mut self) {
        if self.outcome.is_none() {
            self.finish(Err(BackupError::Cancelled));
        }
    }

    /// The next step.
    pub fn next_action(&mut self) -> BackupAction {
        loop {
            if let Some(outcome) = &self.outcome {
                return BackupAction::Done(outcome.clone());
            }
            match self.current.take() {
                Some((item, reader)) if reader.is_done() => {
                    if let Err(e) = self.store(item, reader) {
                        self.finish(Err(e));
                    }
                }
                Some((item, mut reader)) => {
                    let request = reader.next_request();
                    self.current = Some((item, reader));
                    return match (request, item) {
                        (None, _) => BackupAction::Wait,
                        // Its RQ1 carries no size, unlike a block's.
                        (Some(_), BackupItem::ExpansionSlots) => {
                            BackupAction::Read(expansion_slots::build_read_request(self.device_id))
                        }
                        (Some(rq1), _) => BackupAction::Read(rq1),
                    };
                }
                None => match self.items.next() {
                    Some(item) => {
                        let reader = BlockReader::new(self.device_id, item.blocks());
                        self.current = Some((item, reader));
                    }
                    None => self.finish(Ok(self.backup.clone())),
                },
            }
        }
    }

    /// Feed an incoming DT1. Returns `true` if it belonged to the read in
    /// flight.
    pub fn on_read(&mut self, address: &Address, data: &[u8]) -> bool {
        self.current
            .as_mut()
            .is_some_and(|(_, reader)| reader.on_dt1(address, data))
    }

    /// The host's reply timeout elapsed: request the current block again,
    /// or fail the backup once it has been sent again [`MAX_RETRIES`] times.
    pub fn on_timeout(&mut self) {
        if let Some((item, reader)) = &mut self.current
            && let Err(address) = reader.retry(MAX_RETRIES)
        {
            let item = *item;
            self.finish(Err(BackupError::Timeout { item, address }));
        }
    }

    fn finish(&mut self, outcome: Result<Backup, BackupError>) {
        self.current = None;
        self.outcome = Some(outcome);
    }

    /// Keep what `reader` read of `item`.
    fn store(&mut self, item: BackupItem, reader: BlockReader) -> Result<(), BackupError> {
        let blocks: Vec<Vec<u8>> = reader
            .result()
            .into_iter()
            .map(|read| match read.data {
                BlockData::Complete(data) => data,
                _ => unreachable!("an incomplete block is retried or fails the backup"),
            })
            .collect();
        match item {
            BackupItem::ExpansionSlots => {
                self.backup.expansion_slots = ExpansionSlots::from_values(&blocks[0])?;
            }
            BackupItem::SystemCommon => self.backup.system_common.copy_from_slice(&blocks[0]),
            BackupItem::Slot { kind, slot } => self.backup.pack.entries.push(
                PackEntry::new(kind, Some(slot), blocks)
                    .expect("blocks were read from the type's own layout"),
            ),
        }
        Ok(())
    }
}

/// User slots of type `kind`.
pub(super) fn slot_count(kind: ChunkType) -> u16 {
    user_memory(kind).map_or(0, |m| m.slot_count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{sysex, system};

    const SLOTS: [u8; SLOT_COUNT] = [0x03, 0x05, 0x07, 0x08];

    fn rq1_address(rq1: &[u8]) -> Address {
        Address::new(rq1[7], rq1[8], rq1[9], rq1[10])
    }

    /// The canned reply to the block at `address`: its bytes repeat the
    /// address, so every slot differs.
    fn reply(address: Address, len: usize) -> Vec<u8> {
        if address == SLOT_READ_ADDR {
            return SLOTS.to_vec();
        }
        address.0.into_iter().cycle().take(len).collect()
    }

    /// Answer the request `rq1`.
    fn answer(backup: &mut DeviceBackup, rq1: &[u8]) {
        let address = rq1_address(rq1);
        let size = DataSize::new(rq1[11], rq1[12], rq1[13], rq1[14]);
        assert!(backup.on_read(&address, &reply(address, size.value() as usize)));
    }

    /// Answer everything; returns the requests and the outcome.
    fn run(backup: &mut DeviceBackup) -> (Vec<Vec<u8>>, Result<Backup, BackupError>) {
        let mut requests = Vec::new();
        loop {
            match backup.next_action() {
                BackupAction::Read(rq1) => {
                    answer(backup, &rq1);
                    requests.push(rq1);
                }
                BackupAction::Wait => panic!("every request was answered"),
                BackupAction::Done(outcome) => return (requests, outcome),
            }
        }
    }

    /// Let every request time out until the backup ends.
    fn run_dead(backup: &mut DeviceBackup) -> (Vec<Vec<u8>>, Result<Backup, BackupError>) {
        let mut requests = Vec::new();
        loop {
            match backup.next_action() {
                BackupAction::Read(rq1) => requests.push(rq1),
                BackupAction::Wait => backup.on_timeout(),
                BackupAction::Done(outcome) => return (requests, outcome),
            }
        }
    }

    fn next_read(backup: &mut DeviceBackup) -> Vec<u8> {
        match backup.next_action() {
            BackupAction::Read(rq1) => rq1,
            other => panic!("expected a read, got {other:?}"),
        }
    }

    #[test]
    fn reads_every_slot_once_in_order() {
        let mut session = DeviceBackup::new(0x11);
        let (requests, outcome) = run(&mut session);
        let backup = outcome.unwrap();

        let mut expected = vec![
            expansion_slots::build_read_request(0x11),
            system::build_read_request(0x11),
        ];
        for kind in SOUND_CHUNKS {
            let memory = user_memory(kind).unwrap();
            for slot in 0..memory.slot_count {
                let base = memory.user_address(slot).unwrap();
                expected.extend(
                    memory
                        .blocks(base)
                        .map(|(address, size)| sysex::build_rq1(0x11, &address, &size)),
                );
            }
        }
        assert!(requests == expected);

        let counts = [64, 256, 32, 512, 256, 64];
        for (kind, count) in SOUND_CHUNKS.into_iter().zip(counts) {
            let memory = user_memory(kind).unwrap();
            let entries: Vec<_> = backup.pack.of_kind(kind).collect();
            assert_eq!(entries.len(), count, "{kind}");
            for (slot, entry) in (0..).zip(entries) {
                assert_eq!(entry.slot(), Some(slot));
                let base = memory.user_address(slot).unwrap();
                for ((address, size), data) in memory.blocks(base).zip(entry.blocks()) {
                    assert_eq!(*data, reply(address, size.value() as usize));
                }
            }
        }
        assert_eq!(backup.pack.entries.len(), 1184);
        assert_eq!(
            backup.system_common[..],
            reply(SYSTEM_COMMON, SYSTEM_COMMON_LEN)
        );
        assert_eq!(backup.expansion_slots.values(), SLOTS);
        assert!(session.progress().iter().all(|p| p.read == p.total));
    }

    #[test]
    fn a_timeout_is_retried() {
        let mut session = DeviceBackup::new(0x10);
        for _ in 0..3 {
            // Every block has its own retries.
            let first = next_read(&mut session);
            for _ in 0..MAX_RETRIES {
                assert_eq!(session.next_action(), BackupAction::Wait);
                session.on_timeout();
                assert_eq!(next_read(&mut session), first);
            }
            answer(&mut session, &first);
        }
        assert!(run(&mut session).1.is_ok());
    }

    /// A packet lost from a split reply is asked for again too.
    #[test]
    fn a_partial_reply_is_retried() {
        let mut session = DeviceBackup::new(0x10);
        let rq1 = next_read(&mut session);
        answer(&mut session, &rq1);
        let system = next_read(&mut session);
        assert!(session.on_read(&SYSTEM_COMMON, &[0x02; 8]));
        assert_eq!(session.next_action(), BackupAction::Wait);
        session.on_timeout();
        assert_eq!(next_read(&mut session), system);
        answer(&mut session, &system);
        let backup = run(&mut session).1.unwrap();
        assert_eq!(
            backup.system_common[..],
            reply(SYSTEM_COMMON, SYSTEM_COMMON_LEN)
        );
    }

    #[test]
    fn no_reply_fails_the_session() {
        let mut session = DeviceBackup::new(0x10);
        for _ in 0..2 {
            let rq1 = next_read(&mut session);
            answer(&mut session, &rq1);
        }
        let (requests, outcome) = run_dead(&mut session);
        assert_eq!(requests.len(), 1 + usize::from(MAX_RETRIES));
        assert_eq!(
            outcome,
            Err(BackupError::Timeout {
                item: BackupItem::Slot {
                    kind: ChunkType::StudioSet,
                    slot: 0
                },
                address: Address::new(0x2F, 0x00, 0x00, 0x00),
            })
        );
    }

    #[test]
    fn unknown_expansion_fails_the_session() {
        let mut session = DeviceBackup::new(0x10);
        next_read(&mut session);
        assert!(session.on_read(&SLOT_READ_ADDR, &[0x7F, 0, 0, 0]));
        assert_eq!(
            session.next_action(),
            BackupAction::Done(Err(SlotsError::UnknownValue(0x7F).into()))
        );
    }

    #[test]
    fn cancel_stops_and_ignores_late_replies() {
        let mut session = DeviceBackup::new(0x10);
        next_read(&mut session);
        session.cancel();
        assert!(!session.on_read(&SLOT_READ_ADDR, &SLOTS));
        session.on_timeout();
        assert_eq!(
            session.next_action(),
            BackupAction::Done(Err(BackupError::Cancelled))
        );
    }

    #[test]
    fn progress_counts_slots_by_type() {
        let mut session = DeviceBackup::new(0x10);
        while session.progress()[0].read < 2 {
            let rq1 = next_read(&mut session);
            answer(&mut session, &rq1);
        }
        assert_eq!(
            session.progress()[..2],
            [
                BackupProgress {
                    kind: ChunkType::StudioSet,
                    read: 2,
                    total: 64
                },
                BackupProgress {
                    kind: ChunkType::PcmSynthTone,
                    read: 0,
                    total: 256
                },
            ]
        );
    }
}
