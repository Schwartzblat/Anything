//! How an NTFS volume is read: directly (the process is elevated) or through the Anything
//! service (a normal user process). Both give the same parsed metadata.

use super::ntfs::{self, FullRecord, MftSink};
use super::usn::{self, Journal, ReadResult};
use crate::service;
use std::io;
use std::time::Duration;

pub enum NtfsAccess {
    Local { vol: ntfs::NtfsVolume, reader: Option<usn::Reader> },
    Service { client: service::Client },
}

impl NtfsAccess {
    /// Direct access when elevated, otherwise through the service.
    pub fn open(letter: char) -> Result<NtfsAccess, String> {
        if crate::util::is_elevated() {
            let vol = ntfs::NtfsVolume::open(letter).map_err(|e| format!("cannot open volume: {e}"))?;
            return Ok(NtfsAccess::Local { vol, reader: None });
        }
        let mut client = service::Client::connect(Duration::from_secs(5)).map_err(|e| format!("Anything service unavailable: {e}"))?;
        client.open(letter).map_err(|e| format!("cannot open volume through the service: {e}"))?;
        Ok(NtfsAccess::Service { client })
    }

    pub fn via_service(&self) -> bool {
        matches!(self, NtfsAccess::Service { .. })
    }

    pub fn serial(&self) -> u64 {
        match self {
            NtfsAccess::Local { vol, .. } => vol.serial,
            NtfsAccess::Service { client, .. } => client.serial(),
        }
    }

    pub fn journal_query(&self) -> Result<Journal, u32> {
        match self {
            NtfsAccess::Local { vol, .. } => usn::query(&vol.h),
            NtfsAccess::Service { client, .. } => client.journal_query(),
        }
    }

    pub fn journal_create(&self) -> Result<(), u32> {
        match self {
            NtfsAccess::Local { vol, .. } => usn::create(&vol.h),
            NtfsAccess::Service { client, .. } => client.journal_create(),
        }
    }

    /// Read and parse the volume's whole MFT into `sink` (an `ntfs::MftBuilder` builds the
    /// index from it as it arrives).
    pub fn read_mft(&self, threads: usize, sink: &mut dyn MftSink, progress: &(dyn Fn(u64, u64) + Sync), stop: &(dyn Fn() -> bool + Sync)) -> io::Result<()> {
        match self {
            NtfsAccess::Local { vol, .. } => ntfs::read_mft(vol, threads, sink, progress, stop),
            NtfsAccess::Service { client, .. } => client.read_mft(sink, progress, stop),
        }
    }

    /// Current state of each record; records that couldn't be read are left out.
    pub fn read_records(&self, recs: &[u32]) -> Vec<(u32, Option<FullRecord>)> {
        match self {
            NtfsAccess::Local { vol, .. } => recs.iter().filter_map(|&r| ntfs::read_full_record(vol, r).ok().map(|x| (r, x))).collect(),
            NtfsAccess::Service { client, .. } => match client.read_records(recs) {
                Ok(v) => v.into_iter().filter_map(|(r, x)| x.ok().map(|x| (r, x))).collect(),
                Err(e) => {
                    crate::log_warn!("reading records through the service failed: {e}");
                    Vec::new()
                }
            },
        }
    }

    pub fn usn_read(&mut self, start: i64, journal_id: u64, wait_ms: u32) -> Result<ReadResult, u32> {
        match self {
            NtfsAccess::Local { vol, reader } => {
                if reader.is_none() {
                    *reader = Some(usn::Reader::new(vol.letter).map_err(|e| e.raw_os_error().unwrap_or(1) as u32)?);
                }
                reader.as_mut().unwrap().read(start, journal_id, wait_ms)
            }
            NtfsAccess::Service { client, .. } => client.usn_read(start, journal_id, wait_ms),
        }
    }

    pub fn usn_cancel(&mut self) {
        match self {
            NtfsAccess::Local { reader, .. } => {
                if let Some(r) = reader.as_mut() {
                    r.cancel();
                }
            }
            NtfsAccess::Service { client, .. } => client.usn_cancel(),
        }
    }
}
