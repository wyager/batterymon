//! Over-the-air updates over Ethernet, with a software rollback guard.
//!
//! The bootloader espflash ships is built without auto-rollback, so a new
//! image that crashes at boot would otherwise be booted forever. Instead:
//!
//! 1. An upload is written to the inactive OTA slot, which is then activated
//!    with state [`OtaImageState::New`].
//! 2. On every boot of a `New` image, [`check_boot`] increments a counter in
//!    RTC memory (which survives resets). After [`MAX_UNVALIDATED_BOOTS`]
//!    tries it marks the image invalid, switches back to the other slot and
//!    resets.
//! 3. The RTC watchdog is armed while unvalidated, so hangs also reset (and
//!    count as a failed boot).
//! 4. Once the app is healthy (network up for a while), [`mark_valid`] makes
//!    the image permanent.
//!
//! Images flashed over USB have no OTA data ([`BootStatus::Trusted`]).

use esp_bootloader_esp_idf::{
    ota::OtaImageState,
    ota_updater::OtaUpdater,
    partitions::{AppPartitionSubType, Error as PartitionError, PARTITION_TABLE_MAX_LEN},
};
use esp_storage::FlashStorage;

pub const MAX_UNVALIDATED_BOOTS: u32 = 3;
/// First byte of every ESP app image.
const IMAGE_MAGIC: u8 = 0xE9;
pub const SECTOR: usize = 4096;

/// Flash plus the scratch buffer the partition-table reader needs.
pub struct FlashCtx {
    pub flash: FlashStorage<'static>,
    pt_buf: [u8; PARTITION_TABLE_MAX_LEN],
}

impl FlashCtx {
    pub fn new(flash: FlashStorage<'static>) -> Self {
        Self {
            flash,
            pt_buf: [0; PARTITION_TABLE_MAX_LEN],
        }
    }

    fn updater(&mut self) -> Result<OtaUpdater<'_, 'static>, PartitionError> {
        OtaUpdater::new(&mut self.flash, &mut self.pt_buf)
    }

    pub fn selected_slot(&mut self) -> Option<AppPartitionSubType> {
        self.updater().ok()?.selected_partition().ok()
    }

    pub fn ota_state(&mut self) -> Option<OtaImageState> {
        self.updater().ok()?.current_ota_state().ok()
    }
}

// ── Boot guard ─────────────────────────────────────────────────────────────

const GUARD_MAGIC: u32 = 0xB007_5AFE;

/// `[magic, unvalidated boot attempts]`. Kept in RTC fast memory so it
/// survives panics, software resets and watchdog resets (not power loss).
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut BOOT_GUARD: [u32; 2] = [0; 2];

fn guard_bump() -> u32 {
    // SAFETY: single-core access before any tasks are spawned, or from the
    // one health task afterwards. Volatile so the write isn't elided.
    unsafe {
        let p = &raw mut BOOT_GUARD;
        let [magic, attempts] = core::ptr::read_volatile(p);
        let attempts = if magic == GUARD_MAGIC {
            attempts.saturating_add(1)
        } else {
            1
        };
        core::ptr::write_volatile(p, [GUARD_MAGIC, attempts]);
        attempts
    }
}

fn guard_clear() {
    // SAFETY: see guard_bump.
    unsafe { core::ptr::write_volatile(&raw mut BOOT_GUARD, [GUARD_MAGIC, 0]) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootStatus {
    /// Flashed over USB or already validated.
    Trusted,
    /// Freshly OTA'd and not yet proven healthy.
    Unvalidated { attempt: u32 },
}

/// Run early in `main`. May not return (rolls back and resets).
pub fn check_boot(ctx: &mut FlashCtx) -> BootStatus {
    let state = ctx.ota_state();
    log::info!("OTA slot {:?} state {:?}", ctx.selected_slot(), state);
    match state {
        Some(OtaImageState::New | OtaImageState::PendingVerify) => {}
        // No OTA data (USB flash), Valid, or Undefined.
        _ => {
            guard_clear();
            return BootStatus::Trusted;
        }
    }

    let attempt = guard_bump();
    if attempt <= MAX_UNVALIDATED_BOOTS {
        log::warn!(
            "unvalidated OTA image, boot attempt {}/{}",
            attempt,
            MAX_UNVALIDATED_BOOTS
        );
        return BootStatus::Unvalidated { attempt };
    }

    log::error!(
        "OTA image failed {} boots; rolling back",
        MAX_UNVALIDATED_BOOTS
    );
    let result = (|| -> Result<(), PartitionError> {
        let mut ota = ctx.updater()?;
        ota.set_current_ota_state(OtaImageState::Invalid)?;
        // With two OTA slots, "next" is the previous image.
        ota.activate_next_partition()?;
        ota.set_current_ota_state(OtaImageState::Valid)
    })();
    if let Err(e) = result {
        log::error!("rollback failed: {:?}", e);
    }
    guard_clear();
    esp_hal::system::software_reset()
}

/// Mark the running image as good. No-op if it already is.
pub fn mark_valid(ctx: &mut FlashCtx) -> Result<bool, PartitionError> {
    let mut ota = ctx.updater()?;
    let changed = match ota.current_ota_state() {
        Ok(OtaImageState::New | OtaImageState::PendingVerify) => {
            ota.set_current_ota_state(OtaImageState::Valid)?;
            true
        }
        _ => false,
    };
    guard_clear();
    Ok(changed)
}

// ── Upload ─────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadError {
    Partition(PartitionError),
    TooLarge {
        len: usize,
        capacity: usize,
    },
    NotAnImage,
    /// Chunks must be sector-aligned and in order.
    Misaligned,
    Short {
        expected: usize,
        got: usize,
    },
}

impl From<PartitionError> for UploadError {
    fn from(e: PartitionError) -> Self {
        UploadError::Partition(e)
    }
}

/// Streams an image into the inactive slot. Create with [`Upload::begin`],
/// feed whole sectors with [`Upload::write`], then [`Upload::finish`].
pub struct Upload {
    expected_len: usize,
    written: usize,
    pub slot: AppPartitionSubType,
}

impl Upload {
    pub fn begin(ctx: &mut FlashCtx, len: usize) -> Result<Self, UploadError> {
        let mut ota = ctx.updater()?;
        let (region, slot) = ota.next_partition()?;
        let capacity = region.partition_size();
        if len > capacity {
            return Err(UploadError::TooLarge { len, capacity });
        }
        Ok(Self {
            expected_len: len,
            written: 0,
            slot,
        })
    }

    /// `data` must be a full sector, except for the final chunk.
    pub fn write(&mut self, ctx: &mut FlashCtx, data: &[u8]) -> Result<(), UploadError> {
        if self.written == 0 && data.first() != Some(&IMAGE_MAGIC) {
            return Err(UploadError::NotAnImage);
        }
        if !self.written.is_multiple_of(SECTOR) || self.written + data.len() > self.expected_len {
            return Err(UploadError::Misaligned);
        }
        let mut ota = ctx.updater()?;
        let (mut region, slot) = ota.next_partition()?;
        if slot != self.slot {
            return Err(UploadError::Partition(PartitionError::Invalid));
        }
        region.write(self.written as u32, data)?;
        self.written += data.len();
        Ok(())
    }

    pub fn written(&self) -> usize {
        self.written
    }

    /// Activates the new slot (state `New`). Takes effect on next reset.
    pub fn finish(self, ctx: &mut FlashCtx) -> Result<AppPartitionSubType, UploadError> {
        if self.written != self.expected_len {
            return Err(UploadError::Short {
                expected: self.expected_len,
                got: self.written,
            });
        }
        let mut ota = ctx.updater()?;
        ota.activate_next_partition()?;
        ota.set_current_ota_state(OtaImageState::New)?;
        Ok(self.slot)
    }
}
