//! 24-uursschema met lineaire interpolatie tussen setpoints, inclusief
//! wrap-around over middernacht (zelfde gedrag als de oude C++-firmware).

use crate::{CHANNELS, MAX_SETPOINTS, MINUTES_PER_DAY};
use heapless::Vec;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Setpoint {
    /// Minuut van de dag, 0..1439.
    pub time_min: u16,
    /// Duty cycle per kanaal in procent, 0.0..=100.0.
    pub duty: [f32; CHANNELS],
}

/// Setpoints in de volgorde waarin de webapp ze stuurde (zo komen ze bij READ
/// ook in dezelfde tabelvolgorde terug). Interpolatie sorteert intern.
pub type Setpoints = Vec<Setpoint, MAX_SETPOINTS>;

/// `x mod 1440` voor f32, altijd in 0..1440 (f32::rem_euclid zit alleen in std).
fn wrap_day(x: f32) -> f32 {
    let day = MINUTES_PER_DAY as f32;
    let r = x % day;
    if r < 0.0 { r + day } else { r }
}

/// Duty cycle (procent per kanaal) op een gegeven moment van de dag.
/// `minute_of_day` mag een fractie zijn (seconden-resolutie), bereik 0..1440.
pub fn duty_at(points: &[Setpoint], minute_of_day: f32) -> [f32; CHANNELS] {
    let mut sorted: Setpoints = Vec::new();
    for p in points {
        let _ = sorted.push(*p);
    }
    // Insertion sort: stabiel en zonder alloc; hooguit 6 elementen.
    for i in 1..sorted.len() {
        let mut j = i;
        while j > 0 && sorted[j - 1].time_min > sorted[j].time_min {
            sorted.swap(j - 1, j);
            j -= 1;
        }
    }

    match sorted.len() {
        0 => return [0.0; CHANNELS],
        1 => return sorted[0].duty,
        _ => {}
    }

    let day = MINUTES_PER_DAY as f32;
    let t = wrap_day(minute_of_day);

    // prev = laatste setpoint met tijd <= t (anders: de laatste van gisteren)
    // next = eerste setpoint met tijd  > t (anders: de eerste van morgen)
    let prev = sorted.iter().rev().find(|p| p.time_min as f32 <= t).unwrap_or(&sorted[sorted.len() - 1]);
    let next = sorted.iter().find(|p| p.time_min as f32 > t).unwrap_or(&sorted[0]);

    let mut span = wrap_day(next.time_min as f32 - prev.time_min as f32);
    if span == 0.0 {
        span = day; // alle setpoints op hetzelfde tijdstip
    }
    let elapsed = wrap_day(t - prev.time_min as f32);
    let frac = (elapsed / span).clamp(0.0, 1.0);

    let mut out = [0.0; CHANNELS];
    for (c, o) in out.iter_mut().enumerate() {
        *o = (prev.duty[c] + (next.duty[c] - prev.duty[c]) * frac).clamp(0.0, 100.0);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sp(t: u16, v: f32) -> Setpoint {
        Setpoint { time_min: t, duty: [v; CHANNELS] }
    }

    #[test]
    fn lege_lijst_is_uit() {
        assert_eq!(duty_at(&[], 600.0), [0.0; CHANNELS]);
    }

    #[test]
    fn interpoleert_lineair() {
        let pts = [sp(360, 0.0), sp(480, 60.0)];
        assert_eq!(duty_at(&pts, 360.0)[0], 0.0);
        assert_eq!(duty_at(&pts, 420.0)[0], 30.0);
        assert_eq!(duty_at(&pts, 480.0)[0], 60.0);
    }

    #[test]
    fn wrapt_over_middernacht() {
        // 22:00 = 40%, 02:00 = 0% -> om middernacht (halverwege 4 uur) 20%
        let pts = [sp(120, 0.0), sp(1320, 40.0)];
        assert!((duty_at(&pts, 0.0)[0] - 20.0).abs() < 1e-4);
        assert!((duty_at(&pts, 1380.0)[0] - 30.0).abs() < 1e-4);
        assert!((duty_at(&pts, 60.0)[0] - 10.0).abs() < 1e-4);
    }

    #[test]
    fn volgorde_van_invoer_maakt_niet_uit() {
        let a = [sp(600, 10.0), sp(300, 50.0), sp(900, 90.0)];
        let b = [sp(300, 50.0), sp(600, 10.0), sp(900, 90.0)];
        for m in [0.0, 299.0, 450.0, 750.0, 1200.0] {
            assert_eq!(duty_at(&a, m), duty_at(&b, m));
        }
    }

    #[test]
    fn standaardprofiel_webapp() {
        // biolights_default_config.json: 06:00 IR=4, 09:00 IR=8 -> 07:30 IR=6
        let mut p1 = sp(360, 0.0);
        p1.duty[5] = 4.0;
        let mut p2 = sp(540, 0.0);
        p2.duty[5] = 8.0;
        assert!((duty_at(&[p1, p2], 450.0)[5] - 6.0).abs() < 1e-4);
    }
}
