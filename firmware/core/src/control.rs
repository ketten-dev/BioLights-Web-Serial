//! Daglichtcompensatie ("daylight harvesting").
//!
//! De setpoints zijn de **wenswaarde**: hoeveel licht de plant per kanaal moet
//! krijgen, uitgedrukt in % van dat lampkanaal op vol vermogen, daglicht
//! inbegrepen. De sensor meet lamp + daglicht samen. Met een kalibratie (hoe
//! ziet de sensor elk kanaal?) is het daglicht te schatten als
//! `gemeten - lamp`, en hoeven de lampen alleen het tekort aan te vullen.
//!
//! Alles werkt in "basic counts" van de sensor (ruwe telling gedeeld door
//! gain x integratietijd), zodat de gain onderweg mag veranderen.

use crate::CHANNELS;

/// Gemeten banden die meedoen in de regeling: F1..F8, Clear, NIR (niet Flicker).
pub const BANDS: usize = 10;
pub type BandVec = [f32; BANDS];

/// Hoeveel een duty-wijziging per regelstap (1 s) maximaal mag zijn, in %.
pub const MAX_STEP_PER_S: f32 = 10.0;
/// Kanalen met minder respons dan deze fractie van het sterkste kanaal ziet de
/// sensor niet betrouwbaar (bv. UV/IR buiten de banden): die volgen hun setpoint.
pub const MIN_RELATIVE_RESPONSE: f32 = 0.02;

/// Ruwe sensortelling -> basic counts (telling per gain per ms integratie).
pub fn basic_counts(raw: u16, gain: f32, integration_ms: f32) -> f32 {
    raw as f32 / (gain * integration_ms)
}

/// Respons van elke band op 1% duty van elk kanaal (basic counts per %).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Calibration {
    pub m: [[f32; CHANNELS]; BANDS],
}

impl Calibration {
    /// Kolom c uit een meting met alleen kanaal c aan (`on`) en alles uit (`off`).
    pub fn set_channel(&mut self, c: usize, off: &BandVec, on: &BandVec, duty_percent: f32) {
        for b in 0..BANDS {
            self.m[b][c] = ((on[b] - off[b]) / duty_percent).max(0.0);
        }
    }

    pub fn zero() -> Self {
        Self { m: [[0.0; CHANNELS]; BANDS] }
    }

    /// Wat de lamp volgens de kalibratie in elke band levert bij deze duty.
    pub fn lamp(&self, duty: &[f32; CHANNELS]) -> BandVec {
        core::array::from_fn(|b| (0..CHANNELS).map(|c| self.m[b][c] * duty[c]).sum())
    }

    fn column_norm2(&self, c: usize) -> f32 {
        (0..BANDS).map(|b| self.m[b][c] * self.m[b][c]).sum()
    }

    /// Welke kanalen de sensor betrouwbaar ziet.
    pub fn measurable(&self) -> [bool; CHANNELS] {
        let norms: [f32; CHANNELS] = core::array::from_fn(|c| self.column_norm2(c));
        let max = norms.iter().cloned().fold(0.0, f32::max);
        let limit = max * MIN_RELATIVE_RESPONSE * MIN_RELATIVE_RESPONSE;
        core::array::from_fn(|c| max > 0.0 && norms[c] > limit)
    }

    /// Geldig als minstens één kanaal zichtbaar is voor de sensor.
    pub fn is_usable(&self) -> bool {
        self.measurable().iter().any(|m| *m)
    }
}

/// Daglicht = gemeten - lamp, per band, nooit negatief.
pub fn ambient(cal: &Calibration, measured: &BandVec, duty: &[f32; CHANNELS]) -> BandVec {
    let lamp = cal.lamp(duty);
    core::array::from_fn(|b| (measured[b] - lamp[b]).max(0.0))
}

/// Gladgestreken daglichtschatting (exponentieel voortschrijdend gemiddelde).
pub fn smooth(prev: Option<&BandVec>, new: &BandVec, alpha: f32) -> BandVec {
    match prev {
        Some(p) => core::array::from_fn(|b| p[b] + alpha * (new[b] - p[b])),
        None => *new,
    }
}

/// Lampstand zodat lamp + daglicht zo goed mogelijk overeenkomt met de lamp
/// op de wenswaarde (kleinste kwadraten in sensorruimte), met per kanaal
/// `0 <= duty <= wenswaarde`. Kanalen die de sensor niet ziet volgen hun
/// wenswaarde. Zonder daglicht is de uitkomst precies de wenswaarde.
pub fn solve(cal: &Calibration, target: &[f32; CHANNELS], ambient: &BandVec) -> [f32; CHANNELS] {
    let measurable = cal.measurable();
    let wanted = cal.lamp(target);
    let y: BandVec = core::array::from_fn(|b| wanted[b] - ambient[b]);
    let mut d = *target;

    // Coördinaat-afdaling met grenzen: klein probleem (6 x 10), convergeert snel.
    for _ in 0..60 {
        for c in 0..CHANNELS {
            if !measurable[c] {
                d[c] = target[c];
                continue;
            }
            let lamp = cal.lamp(&d);
            let mut grad = 0.0;
            let mut norm2 = 0.0;
            for b in 0..BANDS {
                grad += cal.m[b][c] * (lamp[b] - y[b]);
                norm2 += cal.m[b][c] * cal.m[b][c];
            }
            d[c] = (d[c] - grad / norm2).clamp(0.0, target[c]);
        }
    }
    d
}

/// Beweeg `current` richting `goal` met maximaal `max_step` per kanaal.
pub fn ramp(current: &[f32; CHANNELS], goal: &[f32; CHANNELS], max_step: f32) -> [f32; CHANNELS] {
    core::array::from_fn(|c| current[c] + (goal[c] - current[c]).clamp(-max_step, max_step))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Testlamp: elk kanaal vooral in "zijn" band, met wat overlap, en
    /// kanaal 0 (UV) en 5 (IR) bijna onzichtbaar voor de sensor.
    fn cal() -> Calibration {
        let mut c = Calibration::zero();
        // per 1% duty
        c.m[0][0] = 0.0001; // UV: nauwelijks
        c.m[1][1] = 0.010; // Deep Blue -> F2
        c.m[2][1] = 0.002;
        c.m[2][2] = 0.010; // Blue -> F3
        c.m[1][2] = 0.003;
        for row in c.m.iter_mut().take(8) {
            row[3] = 0.003; // White: breed
        }
        c.m[8][3] = 0.010; // White -> Clear
        c.m[6][4] = 0.004; // Hyper Red -> F7
        c.m[7][4] = 0.012; // Hyper Red -> F8
        c.m[9][5] = 0.00005; // IR: nauwelijks
        c
    }

    fn close(a: &[f32; CHANNELS], b: &[f32; CHANNELS], tol: f32) -> bool {
        a.iter().zip(b).all(|(x, y)| (x - y).abs() <= tol)
    }

    #[test]
    fn basic_counts_compenseren_gain_en_tijd() {
        assert_eq!(basic_counts(1000, 8.0, 50.0), 2.5);
        assert_eq!(basic_counts(4000, 32.0, 50.0), 2.5);
    }

    #[test]
    fn zonder_daglicht_precies_de_wenswaarde() {
        let t = [5.0, 40.0, 30.0, 60.0, 45.0, 10.0];
        let d = solve(&cal(), &t, &[0.0; BANDS]);
        assert!(close(&d, &t, 0.05), "{d:?}");
    }

    #[test]
    fn genoeg_rood_daglicht_dan_rood_uit() {
        let c = cal();
        let t = [0.0, 40.0, 30.0, 50.0, 60.0, 0.0];
        // daglicht met precies zoveel rood als de rode lamp op 60% zou geven
        let mut amb = [0.0; BANDS];
        amb[6] = c.m[6][4] * 80.0;
        amb[7] = c.m[7][4] * 80.0;
        let d = solve(&c, &t, &amb);
        assert!(d[4] < 0.5, "rood moet uit: {d:?}");
        assert!((d[1] - 40.0).abs() < 1.0 && (d[2] - 30.0).abs() < 1.0, "blauw ongewijzigd: {d:?}");
    }

    #[test]
    fn half_rood_daglicht_halve_lamp() {
        let c = cal();
        let t = [0.0, 0.0, 0.0, 0.0, 60.0, 0.0];
        let mut amb = [0.0; BANDS];
        amb[6] = c.m[6][4] * 30.0;
        amb[7] = c.m[7][4] * 30.0;
        let d = solve(&c, &t, &amb);
        assert!((d[4] - 30.0).abs() < 0.5, "{d:?}");
    }

    #[test]
    fn nooit_boven_wenswaarde_of_onder_nul() {
        let c = cal();
        let t = [10.0, 20.0, 30.0, 40.0, 50.0, 60.0];
        for amb in [[0.0; BANDS], [100.0; BANDS], [0.3; BANDS]] {
            let d = solve(&c, &t, &amb);
            for i in 0..CHANNELS {
                assert!(d[i] >= 0.0 && d[i] <= t[i] + 1e-4, "{d:?}");
            }
        }
    }

    #[test]
    fn onzichtbare_kanalen_volgen_setpoint() {
        let c = cal();
        assert_eq!(c.measurable(), [false, true, true, true, true, false]);
        let t = [25.0, 0.0, 0.0, 0.0, 0.0, 35.0];
        let d = solve(&c, &t, &[100.0; BANDS]);
        assert_eq!((d[0], d[5]), (25.0, 35.0));
    }

    #[test]
    fn daglicht_schatting_en_kalibratie() {
        let mut c = Calibration::zero();
        let off = [1.0; BANDS];
        let mut on = [1.0; BANDS];
        on[7] = 2.2;
        c.set_channel(4, &off, &on, 100.0);
        assert!((c.m[7][4] - 0.012).abs() < 1e-6);
        let duty = [0.0, 0.0, 0.0, 0.0, 50.0, 0.0];
        let measured = [1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.6, 1.0, 1.0];
        let a = ambient(&c, &measured, &duty);
        assert!((a[7] - 1.0).abs() < 1e-5 && (a[0] - 1.0).abs() < 1e-6);
        assert!(c.is_usable() && !Calibration::zero().is_usable());
    }

    #[test]
    fn ramp_beperkt_stapgrootte() {
        let r = ramp(&[0.0; CHANNELS], &[100.0, 5.0, 0.0, 0.0, 0.0, 0.0], MAX_STEP_PER_S);
        assert_eq!(r[0], 10.0);
        assert_eq!(r[1], 5.0);
    }

    #[test]
    fn smooth_middelt() {
        let a = smooth(Some(&[0.0; BANDS]), &[1.0; BANDS], 0.5);
        assert_eq!(a[0], 0.5);
        assert_eq!(smooth(None, &[1.0; BANDS], 0.5)[0], 1.0);
    }
}
