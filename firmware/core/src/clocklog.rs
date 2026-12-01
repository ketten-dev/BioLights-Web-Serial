//! Logboek van de klok in een eigen flash-sector, zodat de tijd een
//! stroomonderbreking overleeft zonder de flash te slijten.
//!
//! De originele C++-firmware wiste bij elke opslag (elk kwartier) de hele
//! sector: ~35.000 wiscycli per jaar, terwijl de flash er ~100.000 aankan.
//! Hier wordt elk record (4 bytes) achter het vorige geschreven; flash-bits
//! kunnen zonder wissen van 1 naar 0. Pas als de sector vol is (1024 records,
//! ~10,7 dagen bij elk kwartier) wordt hij gewist.
//!
//! Record: minuut (u16 LE) + bitwise complement (u16 LE). Een lege plek is
//! FF FF FF FF; een half geschreven record (stroomuitval tijdens schrijven)
//! klopt niet met zijn complement en wordt overgeslagen.

use crate::MINUTES_PER_DAY;

pub const RECORD_LEN: usize = 4;

pub fn encode(minute_of_day: u16) -> [u8; RECORD_LEN] {
    let m = minute_of_day % MINUTES_PER_DAY;
    let [a, b] = m.to_le_bytes();
    let [c, d] = (!m).to_le_bytes();
    [a, b, c, d]
}

fn decode(rec: &[u8; RECORD_LEN]) -> Option<u16> {
    let m = u16::from_le_bytes([rec[0], rec[1]]);
    let inv = u16::from_le_bytes([rec[2], rec[3]]);
    (m < MINUTES_PER_DAY && inv == !m).then_some(m)
}

fn is_erased(rec: &[u8; RECORD_LEN]) -> bool {
    rec.iter().all(|b| *b == 0xFF)
}

fn records(sector: &[u8]) -> core::slice::Iter<'_, [u8; RECORD_LEN]> {
    sector.as_chunks::<RECORD_LEN>().0.iter()
}

/// Laatst opgeslagen minuut-van-de-dag in de sector, of `None` als er geen is.
pub fn latest(sector: &[u8]) -> Option<u16> {
    records(sector).take_while(|r| !is_erased(r)).filter_map(decode).last()
}

/// Byte-offset van de eerste lege plek, of `None` als de sector vol is
/// (dan eerst wissen en op offset 0 schrijven).
pub fn next_free(sector: &[u8]) -> Option<usize> {
    records(sector).position(is_erased).map(|i| i * RECORD_LEN)
}

/// Kwartier-index (0..95) van een minuut-van-de-dag; de firmware slaat op
/// zodra deze verandert.
pub fn quarter(minute_of_day: u16) -> u16 {
    minute_of_day / 15
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECTOR: usize = 4096;

    fn write(sector: &mut [u8], minute: u16) {
        let off = match next_free(sector) {
            Some(o) => o,
            None => {
                sector.fill(0xFF);
                0
            }
        };
        sector[off..off + RECORD_LEN].copy_from_slice(&encode(minute));
    }

    #[test]
    fn lege_sector() {
        let s = [0xFFu8; SECTOR];
        assert_eq!(latest(&s), None);
        assert_eq!(next_free(&s), Some(0));
    }

    #[test]
    fn laatste_record_wint() {
        let mut s = [0xFFu8; SECTOR];
        for m in [0, 15, 30, 1425] {
            write(&mut s, m);
        }
        assert_eq!(latest(&s), Some(1425));
        assert_eq!(next_free(&s), Some(16));
    }

    #[test]
    fn half_geschreven_record_wordt_genegeerd() {
        let mut s = [0xFFu8; SECTOR];
        write(&mut s, 600);
        // stroom weg tijdens schrijven: alleen de eerste 2 bytes staan er
        s[4] = 0x02;
        s[5] = 0x00;
        assert_eq!(latest(&s), Some(600));
        // volgende write gaat er netjes achter
        write(&mut s, 615);
        assert_eq!(latest(&s), Some(615));
    }

    #[test]
    fn volle_sector_wordt_gewist() {
        let mut s = [0xFFu8; SECTOR];
        for i in 0..(SECTOR / RECORD_LEN) as u16 {
            write(&mut s, i % 1440);
        }
        assert_eq!(next_free(&s), None);
        write(&mut s, 1234);
        assert_eq!(latest(&s), Some(1234));
        assert_eq!(next_free(&s), Some(RECORD_LEN));
    }

    #[test]
    fn oude_of_vreemde_inhoud_is_geen_tijd() {
        let s = [0u8; SECTOR]; // 0/0 klopt niet met complement
        assert_eq!(latest(&s), None);
    }

    #[test]
    fn kwartieren() {
        assert_eq!(quarter(0), 0);
        assert_eq!(quarter(14), 0);
        assert_eq!(quarter(15), 1);
        assert_eq!(quarter(1439), 95);
    }
}
