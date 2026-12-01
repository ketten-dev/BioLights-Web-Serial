//! Persistente configuratie en het binaire formaat waarmee die in de laatste
//! flash-sector staat. Het formaat heeft een magic, een versie en een CRC32,
//! zodat lege of corrupte flash (of de oude C++-layout) nooit als geldig wordt
//! gelezen.
//!
//! Versie 2 voegt daglichtcompensatie en de lampkalibratie toe; een v1-config
//! (firmware 0.2.0) wordt nog gelezen, zodat bestaande schema's blijven staan.

use crate::control::{BANDS, Calibration};
use crate::schedule::{Setpoint, Setpoints};
use crate::sensor::SensorSettings;
use crate::{CHANNELS, LABEL_LEN, Labels, MAX_SETPOINTS, MINUTES_PER_DAY, empty_labels, label_from};

pub const MAGIC: [u8; 4] = *b"BLC1";
pub const VERSION: u8 = 2;
pub const I2C_SPEEDS_KHZ: [u16; 4] = [10, 50, 100, 400];
pub const DEFAULT_I2C_KHZ: u16 = 100;

const HEADER_LEN: usize = 4 + 1 + 1 + 2 + 2 + 1 + 1 + 2 + 2; // magic..sensor
const POINT_LEN: usize = 2 + 2 * CHANNELS;
const V1_BODY_LEN: usize = HEADER_LEN + MAX_SETPOINTS * POINT_LEN + CHANNELS * LABEL_LEN;
/// v2-uitbreiding: compensatie aan/uit, kalibratie aanwezig, 2 reserve, matrix (f32).
const EXT_LEN: usize = 4 + BANDS * CHANNELS * 4;
const BODY_LEN: usize = V1_BODY_LEN + EXT_LEN;
/// Totale grootte van een geserialiseerde config inclusief CRC.
pub const SERIALIZED_LEN: usize = BODY_LEN + 4;
// Moet in één flash-sector passen (gecontroleerd tijdens het compileren).
const _: () = assert!(SERIALIZED_LEN <= 4096);

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// Leeg = nog nooit een SYNC ontvangen (READ geeft dan `EMPTY|...`).
    pub setpoints: Setpoints,
    pub labels: Labels,
    /// Tijd (minuut van de dag) van de laatste SYNC; na een stroomonderbreking
    /// start de klok hier weer (de RP2040 heeft geen RTC met batterij).
    pub synced_time_min: u16,
    pub i2c_khz: u16,
    pub sensor: SensorSettings,
    /// Hoe de sensor elk lampkanaal ziet (uit `CALIBRATE`); nodig voor daglichtcompensatie.
    pub calibration: Option<Calibration>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            setpoints: Setpoints::new(),
            labels: empty_labels(),
            synced_time_min: 0,
            i2c_khz: DEFAULT_I2C_KHZ,
            sensor: SensorSettings::default(),
            calibration: None,
        }
    }
}

impl Config {
    pub fn has_schedule(&self) -> bool {
        !self.setpoints.is_empty()
    }

    pub fn serialize(&self) -> [u8; SERIALIZED_LEN] {
        let mut b = [0u8; SERIALIZED_LEN];
        let mut w = 0;
        let mut put = |bytes: &[u8]| {
            b[w..w + bytes.len()].copy_from_slice(bytes);
            w += bytes.len();
        };
        put(&MAGIC);
        put(&[VERSION, self.setpoints.len() as u8]);
        put(&self.synced_time_min.to_le_bytes());
        put(&self.i2c_khz.to_le_bytes());
        put(&[self.sensor.gain_idx, self.sensor.led_enabled as u8]);
        put(&self.sensor.integration_ms.to_le_bytes());
        put(&self.sensor.led_current_ma.to_le_bytes());
        for i in 0..MAX_SETPOINTS {
            match self.setpoints.get(i) {
                Some(p) => {
                    put(&p.time_min.to_le_bytes());
                    for d in p.duty {
                        // 0.1%-resolutie, net als de %.1f-uitvoer
                        put(&((d.clamp(0.0, 100.0) * 10.0 + 0.5) as u16).to_le_bytes());
                    }
                }
                None => put(&[0u8; POINT_LEN]),
            }
        }
        for l in &self.labels {
            let mut slot = [0u8; LABEL_LEN];
            slot[..l.len()].copy_from_slice(l.as_bytes());
            put(&slot);
        }
        put(&[self.sensor.daylight_compensation as u8, self.calibration.is_some() as u8, 0, 0]);
        let m = self.calibration.map(|c| c.m).unwrap_or([[0.0; CHANNELS]; BANDS]);
        for row in m {
            for v in row {
                put(&v.to_le_bytes());
            }
        }
        let crc = crc32(&b[..BODY_LEN]);
        b[BODY_LEN..].copy_from_slice(&crc.to_le_bytes());
        b
    }

    /// `None` bij lege flash, verkeerde magic/versie of CRC-fout.
    pub fn deserialize(b: &[u8]) -> Option<Self> {
        if b.len() < 5 || b[..4] != MAGIC {
            return None;
        }
        let body_len = match b[4] {
            1 => V1_BODY_LEN,
            VERSION => BODY_LEN,
            _ => return None,
        };
        if b.len() < body_len + 4 {
            return None;
        }
        let crc = u32::from_le_bytes(b[body_len..body_len + 4].try_into().ok()?);
        if crc != crc32(&b[..body_len]) {
            return None;
        }
        let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        let n = (b[5] as usize).min(MAX_SETPOINTS);
        let mut cfg = Config {
            synced_time_min: u16_at(6) % MINUTES_PER_DAY,
            i2c_khz: if I2C_SPEEDS_KHZ.contains(&u16_at(8)) { u16_at(8) } else { DEFAULT_I2C_KHZ },
            sensor: SensorSettings {
                gain_idx: b[10],
                led_enabled: b[11] != 0,
                integration_ms: u16_at(12),
                led_current_ma: u16_at(14),
                daylight_compensation: true,
            }
            .sanitized(),
            ..Config::default()
        };
        for i in 0..n {
            let o = HEADER_LEN + i * POINT_LEN;
            let mut duty = [0.0; CHANNELS];
            for (c, d) in duty.iter_mut().enumerate() {
                *d = (u16_at(o + 2 + 2 * c) as f32 / 10.0).min(100.0);
            }
            let _ = cfg.setpoints.push(Setpoint { time_min: u16_at(o) % MINUTES_PER_DAY, duty });
        }
        let lo = HEADER_LEN + MAX_SETPOINTS * POINT_LEN;
        for (c, l) in cfg.labels.iter_mut().enumerate() {
            let slot = &b[lo + c * LABEL_LEN..lo + (c + 1) * LABEL_LEN];
            let end = slot.iter().position(|x| *x == 0).unwrap_or(LABEL_LEN);
            *l = label_from(core::str::from_utf8(&slot[..end]).unwrap_or(""));
        }
        if body_len == BODY_LEN {
            let e = V1_BODY_LEN;
            cfg.sensor.daylight_compensation = b[e] != 0;
            if b[e + 1] != 0 {
                let mut cal = Calibration::zero();
                for (i, v) in cal.m.iter_mut().flatten().enumerate() {
                    let o = e + 4 + 4 * i;
                    let f = f32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
                    *v = if f.is_finite() && f >= 0.0 { f } else { 0.0 };
                }
                cfg.calibration = cal.is_usable().then_some(cal);
            }
        }
        Some(cfg)
    }
}

/// CRC-32 (IEEE), bitgewijs: klein en snel genoeg voor ~300 bytes.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn voorbeeld() -> Config {
        let mut c = Config::default();
        c.setpoints.push(Setpoint { time_min: 360, duty: [0.0, 0.0, 0.0, 0.0, 0.0, 4.0] }).unwrap();
        c.setpoints.push(Setpoint { time_min: 540, duty: [28.0, 42.5, 56.0, 68.0, 20.0, 100.0] }).unwrap();
        c.labels[0] = label_from("UV");
        c.labels[4] = label_from("Hyper Red");
        c.synced_time_min = 1200;
        c.i2c_khz = 400;
        c.sensor.gain_idx = 7;
        c
    }

    /// Bouw een v1-config (firmware 0.2.0) na: v2-bytes zonder uitbreiding.
    fn als_v1(c: &Config) -> [u8; V1_BODY_LEN + 4] {
        let v2 = c.serialize();
        let mut b = [0u8; V1_BODY_LEN + 4];
        b[..V1_BODY_LEN].copy_from_slice(&v2[..V1_BODY_LEN]);
        b[4] = 1;
        let crc = crc32(&b[..V1_BODY_LEN]);
        b[V1_BODY_LEN..].copy_from_slice(&crc.to_le_bytes());
        b
    }

    #[test]
    fn v1_config_wordt_nog_gelezen() {
        let c = voorbeeld();
        let mut verwacht = c.clone();
        verwacht.calibration = None;
        verwacht.sensor.daylight_compensation = true;
        assert_eq!(Config::deserialize(&als_v1(&c)), Some(verwacht));
    }

    #[test]
    fn kalibratie_heen_en_terug() {
        let mut c = voorbeeld();
        let mut cal = Calibration::zero();
        cal.m[7][4] = 0.012;
        cal.m[2][2] = 0.01;
        c.calibration = Some(cal);
        c.sensor.daylight_compensation = false;
        assert_eq!(Config::deserialize(&c.serialize()), Some(c));
    }

    #[test]
    fn crc_bekende_waarde() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn heen_en_terug() {
        let c = voorbeeld();
        assert_eq!(Config::deserialize(&c.serialize()), Some(c));
    }

    #[test]
    fn lege_flash_en_corruptie_worden_geweigerd() {
        assert_eq!(Config::deserialize(&[0xFF; SERIALIZED_LEN]), None);
        let mut b = voorbeeld().serialize();
        b[20] ^= 1;
        assert_eq!(Config::deserialize(&b), None);
        // oude C++-layout begint met 0xAA55AA55
        let mut old = [0u8; SERIALIZED_LEN];
        old[..4].copy_from_slice(&0xAA55_AA55u32.to_le_bytes());
        assert_eq!(Config::deserialize(&old), None);
    }
}
