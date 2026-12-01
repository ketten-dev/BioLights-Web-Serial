//! Instelbare parameters van de AS7341-spectraalsensor, zoals de webapp ze kent
//! (zie `mock-sensor-scenario.json` in de webapp-repo).

/// Gain-opties; de index is meteen de AGAIN-registerwaarde van de AS7341.
pub const GAINS: [f32; 11] = [0.5, 1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0, 512.0];

pub const INTEGRATION_MS_MIN: u16 = 1;
pub const INTEGRATION_MS_MAX: u16 = 1000;
pub const LED_MA_MIN: u16 = 4;
pub const LED_MA_MAX: u16 = 258;

/// Banden in de volgorde van SENSOR_DATA: label, piekgolflengte (nm), FWHM (nm).
pub const BANDS: [(&str, Option<u16>, Option<u16>); 11] = [
    ("F1", Some(415), Some(26)),
    ("F2", Some(445), Some(30)),
    ("F3", Some(480), Some(36)),
    ("F4", Some(515), Some(39)),
    ("F5", Some(555), Some(39)),
    ("F6", Some(590), Some(40)),
    ("F7", Some(630), Some(50)),
    ("F8", Some(680), Some(52)),
    ("Clear", None, None),
    ("NIR", Some(910), Some(60)),
    ("Flicker", None, None),
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SensorSettings {
    /// Index in [`GAINS`].
    /// Index in [`GAINS`]: de maximale gain. Bij verzadiging (fel daglicht)
    /// schakelt de firmware tijdelijk zelf lager; waarden zijn gain-gecompenseerd.
    pub gain_idx: u8,
    pub integration_ms: u16,
    pub led_enabled: bool,
    pub led_current_ma: u16,
    /// Lampen vullen alleen het tekort aan op het daglicht (vereist kalibratie).
    pub daylight_compensation: bool,
}

impl Default for SensorSettings {
    fn default() -> Self {
        // Zelfde startwaarden als de mock in de webapp.
        Self { gain_idx: 4, integration_ms: 50, led_enabled: false, led_current_ma: 12, daylight_compensation: true }
    }
}

#[derive(Debug, PartialEq)]
pub enum SetError {
    UnknownKey,
    InvalidValue,
}

impl SensorSettings {
    pub fn gain(&self) -> f32 {
        GAINS[self.gain_idx as usize]
    }

    /// Verwerk `SENSOR_SET|key=value`. Getallen buiten bereik worden begrensd
    /// (zoals de mock doet); enum-waarden moeten exact een geldige optie zijn.
    pub fn apply(&mut self, key: &str, value: f32) -> Result<(), SetError> {
        if !value.is_finite() {
            return Err(SetError::InvalidValue);
        }
        match key {
            "gain" => {
                let idx = GAINS.iter().position(|g| *g == value).ok_or(SetError::InvalidValue)?;
                self.gain_idx = idx as u8;
            }
            "integration_time_ms" => {
                let v = value.clamp(INTEGRATION_MS_MIN as f32, INTEGRATION_MS_MAX as f32);
                self.integration_ms = (v + 0.5) as u16;
            }
            "led_enabled" => {
                self.led_enabled = match value {
                    0.0 => false,
                    1.0 => true,
                    _ => return Err(SetError::InvalidValue),
                };
            }
            "daylight_compensation" => {
                self.daylight_compensation = match value {
                    0.0 => false,
                    1.0 => true,
                    _ => return Err(SetError::InvalidValue),
                };
            }
            "led_current_ma" => {
                let v = value.clamp(LED_MA_MIN as f32, LED_MA_MAX as f32);
                // stapgrootte 2 mA vanaf 4 mA
                let steps = ((v - LED_MA_MIN as f32) / 2.0 + 0.5) as u16;
                self.led_current_ma = LED_MA_MIN + steps * 2;
            }
            _ => return Err(SetError::UnknownKey),
        }
        Ok(())
    }

    /// Controleer na het inlezen uit flash; corrupte waarden -> standaard.
    pub fn sanitized(self) -> Self {
        let d = Self::default();
        Self {
            gain_idx: if (self.gain_idx as usize) < GAINS.len() { self.gain_idx } else { d.gain_idx },
            integration_ms: if (INTEGRATION_MS_MIN..=INTEGRATION_MS_MAX).contains(&self.integration_ms) {
                self.integration_ms
            } else {
                d.integration_ms
            },
            led_enabled: self.led_enabled,
            led_current_ma: if (LED_MA_MIN..=LED_MA_MAX).contains(&self.led_current_ma) {
                self.led_current_ma
            } else {
                d.led_current_ma
            },
            daylight_compensation: self.daylight_compensation,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gain_alleen_geldige_opties() {
        let mut s = SensorSettings::default();
        assert_eq!(s.apply("gain", 16.0), Ok(()));
        assert_eq!(s.gain(), 16.0);
        assert_eq!(s.apply("gain", 0.5), Ok(()));
        assert_eq!(s.gain_idx, 0);
        assert_eq!(s.apply("gain", 3.0), Err(SetError::InvalidValue));
        assert_eq!(s.gain(), 0.5);
    }

    #[test]
    fn getallen_worden_begrensd_en_gestapt() {
        let mut s = SensorSettings::default();
        s.apply("integration_time_ms", 5000.0).unwrap();
        assert_eq!(s.integration_ms, 1000);
        s.apply("led_current_ma", 13.0).unwrap();
        assert_eq!(s.led_current_ma, 14);
        s.apply("led_current_ma", 1.0).unwrap();
        assert_eq!(s.led_current_ma, 4);
        assert_eq!(s.apply("bestaat_niet", 1.0), Err(SetError::UnknownKey));
    }
}
