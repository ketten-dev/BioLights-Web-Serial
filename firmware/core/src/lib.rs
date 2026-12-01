//! Hardware-onafhankelijke kern van de BioLights-firmware.
//!
//! Alles hier is `no_std` en zonder RP2040-afhankelijkheden, zodat het op de pc
//! getest kan worden met `cargo test` (zie README). De firmware-crate gebruikt
//! deze modules en voegt alleen de hardware (USB, PWM, flash, I2C) toe.
#![cfg_attr(not(test), no_std)]

pub mod clocklog;
pub mod config;
pub mod control;
pub mod protocol;
pub mod schedule;
pub mod sensor;

/// Aantal PWM-kanalen (GP1..GP6).
pub const CHANNELS: usize = 6;
/// Maximaal aantal setpoints in een schema (de webapp stuurt er altijd 6).
pub const MAX_SETPOINTS: usize = 6;
/// Maximale lengte van een kanaallabel in bytes (langere labels worden afgekapt).
pub const LABEL_LEN: usize = 24;
/// Minuten in een etmaal.
pub const MINUTES_PER_DAY: u16 = 1440;

pub type Label = heapless::String<LABEL_LEN>;
pub type Labels = [Label; CHANNELS];

/// Maak een label van een str, afgekapt op een geldige UTF-8-grens.
pub fn label_from(s: &str) -> Label {
    let mut out = Label::new();
    for ch in s.chars() {
        if out.push(ch).is_err() {
            break;
        }
    }
    out
}

pub fn empty_labels() -> Labels {
    core::array::from_fn(|_| Label::new())
}
