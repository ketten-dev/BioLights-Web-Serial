//! Config in de laatste 4 KB flash-sector (gereserveerd in memory.x).
//!
//! De oude C++-firmware sloeg zijn config op bij offset 1 MB met magic
//! 0xAA55AA55; die layout lezen we bewust niet (labels ontbraken er ook in).

use biolights_core::clocklog;
use biolights_core::config::{Config, SERIALIZED_LEN};
use embassy_rp::flash::{Blocking, ERASE_SIZE, Error, Flash};
use embassy_rp::peripherals::FLASH;

pub const FLASH_SIZE: usize = 2 * 1024 * 1024;
pub const CONFIG_OFFSET: u32 = (FLASH_SIZE - ERASE_SIZE) as u32;
pub const CLOCKLOG_OFFSET: u32 = (FLASH_SIZE - 2 * ERASE_SIZE) as u32;

pub type ConfigFlash = Flash<'static, FLASH, Blocking, FLASH_SIZE>;

fn read_raw(flash: &mut ConfigFlash) -> Result<[u8; SERIALIZED_LEN], Error> {
    let mut buf = [0u8; SERIALIZED_LEN];
    flash.blocking_read(CONFIG_OFFSET, &mut buf)?;
    Ok(buf)
}

/// `None` als er (nog) geen geldige config in flash staat.
pub fn load(flash: &mut ConfigFlash) -> Option<Config> {
    Config::deserialize(&read_raw(flash).ok()?)
}

#[derive(Debug)]
pub enum SaveError {
    Flash,
    Verify,
}

impl From<Error> for SaveError {
    fn from(_: Error) -> Self {
        SaveError::Flash
    }
}

/// Schrijf de config weg en lees terug ter controle. Slaat de erase over als er
/// al exact hetzelfde staat (spaart de flash, ~100k erase-cycli per sector).
pub fn save(flash: &mut ConfigFlash, cfg: &Config) -> Result<(), SaveError> {
    let bytes = cfg.serialize();
    if read_raw(flash)? == bytes {
        return Ok(());
    }
    flash.blocking_erase(CONFIG_OFFSET, CONFIG_OFFSET + ERASE_SIZE as u32)?;
    flash.blocking_write(CONFIG_OFFSET, &bytes)?;
    if read_raw(flash)? != bytes {
        return Err(SaveError::Verify);
    }
    Ok(())
}

fn read_clocklog(flash: &mut ConfigFlash) -> Result<[u8; ERASE_SIZE], Error> {
    let mut sector = [0u8; ERASE_SIZE];
    flash.blocking_read(CLOCKLOG_OFFSET, &mut sector)?;
    Ok(sector)
}

/// Laatst opgeslagen minuut-van-de-dag uit het klok-logboek.
pub fn load_clock(flash: &mut ConfigFlash) -> Option<u16> {
    clocklog::latest(&read_clocklog(flash).ok()?)
}

/// Voeg een klokrecord toe; wist de sector alleen als hij vol is.
pub fn save_clock(flash: &mut ConfigFlash, minute_of_day: u16) -> Result<(), SaveError> {
    let sector = read_clocklog(flash)?;
    let offset = match clocklog::next_free(&sector) {
        Some(o) => o as u32,
        None => {
            flash.blocking_erase(CLOCKLOG_OFFSET, CLOCKLOG_OFFSET + ERASE_SIZE as u32)?;
            0
        }
    };
    flash.blocking_write(CLOCKLOG_OFFSET + offset, &clocklog::encode(minute_of_day))?;
    Ok(())
}
