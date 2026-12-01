//! Het tekstprotocol tussen webapp en controller (regels afgesloten met `\n`).
//! Formaten zijn overgenomen uit de webapp (`index.html`, `js/sensor-protocol.js`)
//! en de format-strings in de oude `pwm_controller.uf2`, zodat de webapp
//! ongewijzigd met deze firmware werkt.

use core::fmt::{self, Write};

use crate::config::I2C_SPEEDS_KHZ;
use crate::control::Calibration;
use crate::schedule::{Setpoint, Setpoints};
use crate::sensor::{BANDS, GAINS, INTEGRATION_MS_MAX, INTEGRATION_MS_MIN, LED_MA_MAX, LED_MA_MIN, SensorSettings};
use crate::{CHANNELS, Labels, MINUTES_PER_DAY, label_from};

/// Maximale lengte van een in- of uitgaande regel.
pub const LINE_LEN: usize = 640;
pub type Line = heapless::String<LINE_LEN>;

// Sync is veel groter dan de andere varianten (schema + labels, ~300 bytes); bewust
// niet geboxt omdat er geen heap is en een commando direct wordt afgehandeld.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, PartialEq)]
pub enum Command<'a> {
    /// `READ` -> `STATE|...` of `EMPTY|...`
    Read,
    /// `SYNC|<tijd>|<t>,v1..v6|...|LABELS,l1..l6` -> opslaan, `ACK`
    Sync { time_min: u16, setpoints: Setpoints, labels: Option<Labels> },
    /// `SENSOR_READ` -> `SENSOR_INFO`, `SENSOR_SETTINGS`, `SENSOR_DATA`
    SensorRead,
    /// `SENSOR_SET|key=value` -> `SENSOR_SETTINGS`
    SensorSet { key: &'a str, value: f32 },
    /// `I2C_CONFIG|<khz>`
    I2cConfig { khz: u16 },
    /// `VERSION` -> `VERSION|...` (nieuw t.o.v. de C++-firmware)
    Version,
    /// `BOOTSEL` -> herstart in de USB-bootloader (nieuw; voor firmware-updates)
    Bootsel,
    /// `CALIBRATE` -> meet hoe de sensor elk lampkanaal ziet (`CAL|...`)
    Calibrate,
}

#[derive(Debug, PartialEq)]
pub enum ParseError {
    Empty,
    UnknownCommand,
    BadTime,
    BadSetpoint,
    NoSetpoints,
    BadValue,
}

impl ParseError {
    pub fn as_str(&self) -> &'static str {
        match self {
            ParseError::Empty => "empty line",
            ParseError::UnknownCommand => "unknown command",
            ParseError::BadTime => "invalid time (expected minutes 0-1439)",
            ParseError::BadSetpoint => "invalid setpoint (expected <minutes>,v1,...,v6 with 0-100)",
            ParseError::NoSetpoints => "SYNC without setpoints",
            ParseError::BadValue => "invalid value",
        }
    }
}

fn parse_minutes(s: &str) -> Result<u16, ParseError> {
    match s.trim().parse::<u16>() {
        Ok(m) if m < MINUTES_PER_DAY => Ok(m),
        _ => Err(ParseError::BadTime),
    }
}

fn parse_setpoint(seg: &str) -> Result<Setpoint, ParseError> {
    let mut it = seg.split(',');
    let time_min = parse_minutes(it.next().ok_or(ParseError::BadSetpoint)?).map_err(|_| ParseError::BadSetpoint)?;
    let mut duty = [0.0; CHANNELS];
    for d in duty.iter_mut() {
        let v: f32 = it
            .next()
            .ok_or(ParseError::BadSetpoint)?
            .trim()
            .parse()
            .map_err(|_| ParseError::BadSetpoint)?;
        if !(0.0..=100.0).contains(&v) {
            return Err(ParseError::BadSetpoint);
        }
        *d = v;
    }
    if it.next().is_some() {
        return Err(ParseError::BadSetpoint);
    }
    Ok(Setpoint { time_min, duty })
}

pub fn parse(line: &str) -> Result<Command<'_>, ParseError> {
    let line = line.trim();
    if line.is_empty() {
        return Err(ParseError::Empty);
    }
    let (head, rest) = match line.split_once('|') {
        Some((h, r)) => (h, Some(r)),
        None => (line, None),
    };
    match (head, rest) {
        ("READ", None) => Ok(Command::Read),
        ("SENSOR_READ", None) => Ok(Command::SensorRead),
        ("VERSION", None) => Ok(Command::Version),
        ("BOOTSEL", None) => Ok(Command::Bootsel),
        ("CALIBRATE", None) => Ok(Command::Calibrate),
        ("SYNC", Some(rest)) => {
            let mut parts = rest.split('|');
            let time_min = parse_minutes(parts.next().unwrap_or(""))?;
            let mut setpoints = Setpoints::new();
            let mut labels = None;
            for part in parts {
                if let Some(l) = part.strip_prefix("LABELS,") {
                    let mut ls: Labels = crate::empty_labels();
                    for (slot, name) in ls.iter_mut().zip(l.split(',')) {
                        *slot = label_from(name.trim());
                    }
                    labels = Some(ls);
                } else if part.is_empty() {
                    continue;
                } else {
                    setpoints.push(parse_setpoint(part)?).map_err(|_| ParseError::BadSetpoint)?;
                }
            }
            if setpoints.is_empty() {
                return Err(ParseError::NoSetpoints);
            }
            Ok(Command::Sync { time_min, setpoints, labels })
        }
        ("SENSOR_SET", Some(rest)) => {
            let (key, value) = rest.split_once('=').ok_or(ParseError::BadValue)?;
            let value = value.trim().parse().map_err(|_| ParseError::BadValue)?;
            Ok(Command::SensorSet { key: key.trim(), value })
        }
        ("I2C_CONFIG", Some(rest)) => match rest.trim().parse::<u16>() {
            Ok(khz) if I2C_SPEEDS_KHZ.contains(&khz) => Ok(Command::I2cConfig { khz }),
            _ => Err(ParseError::BadValue),
        },
        _ => Err(ParseError::UnknownCommand),
    }
}

/// `STATE|TIME,<min>|<t>,v1..v6|...|LABELS,...`, of `EMPTY|TIME,<min>` zonder schema.
pub fn write_state(out: &mut impl Write, now_min: u16, setpoints: &[Setpoint], labels: &Labels) -> fmt::Result {
    if setpoints.is_empty() {
        return write!(out, "EMPTY|TIME,{now_min}");
    }
    write!(out, "STATE|TIME,{now_min}")?;
    for p in setpoints {
        write!(out, "|{}", p.time_min)?;
        for d in p.duty {
            write!(out, ",{d:.1}")?;
        }
    }
    out.write_str("|LABELS")?;
    for l in labels {
        write!(out, ",{l}")?;
    }
    Ok(())
}

pub fn write_duty(out: &mut impl Write, duty: &[f32; CHANNELS]) -> fmt::Result {
    out.write_str("DUTY|")?;
    for (i, d) in duty.iter().enumerate() {
        if i > 0 {
            out.write_char(',')?;
        }
        write!(out, "{d:.1}")?;
    }
    Ok(())
}

pub fn write_sensor_info(out: &mut impl Write, name: &str, present: bool) -> fmt::Result {
    write!(out, "SENSOR_INFO|{name}|{}|{}", BANDS.len(), present as u8)?;
    for (label, wl, fwhm) in BANDS {
        write!(out, "|{label},")?;
        if let Some(wl) = wl {
            write!(out, "{wl}")?;
        }
        out.write_char(',')?;
        if let Some(fw) = fwhm {
            write!(out, "{fw}")?;
        }
    }
    Ok(())
}

pub fn write_sensor_settings(out: &mut impl Write, s: &SensorSettings) -> fmt::Result {
    out.write_str("SENSOR_SETTINGS|gain,enum")?;
    for g in GAINS {
        write!(out, ",{g}")?;
    }
    write!(out, ",{}", s.gain())?;
    write!(out, "|integration_time_ms,number,{INTEGRATION_MS_MIN},{INTEGRATION_MS_MAX},1,{}", s.integration_ms)?;
    write!(out, "|led_enabled,enum,0,1,{}", s.led_enabled as u8)?;
    write!(out, "|led_current_ma,number,{LED_MA_MIN},{LED_MA_MAX},2,{}", s.led_current_ma)?;
    write!(out, "|daylight_compensation,enum,0,1,{}", s.daylight_compensation as u8)
}

/// `SENSOR_DATA|...` (gemeten), `SENSOR_LAMP|...` (lampbijdrage) of
/// `SENSOR_TARGET|...` (wenswaarde), alle in basic counts per band.
pub fn write_band_line(out: &mut impl Write, kind: &str, values: &[f32]) -> fmt::Result {
    write!(out, "{kind}|")?;
    for (i, v) in values.iter().enumerate() {
        if i > 0 {
            out.write_char(',')?;
        }
        write!(out, "{v:.6}")?;
    }
    Ok(())
}

/// `SENSOR_CAL|<kanaal 1-6>|...`: kalibratiekolom van één kanaal (basic counts per
/// 1% duty, per band). Wetenschappelijke notatie, zodat kleine waarden (hoge gain,
/// lange integratietijd) hun precisie houden; de webapp leest het met parseFloat.
pub fn write_cal_line(out: &mut impl Write, cal: &Calibration, channel: usize) -> fmt::Result {
    write!(out, "SENSOR_CAL|{}|", channel + 1)?;
    for (b, row) in cal.m.iter().enumerate() {
        if b > 0 {
            out.write_char(',')?;
        }
        write!(out, "{:e}", row[channel])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::empty_labels;

    // Precies wat sendSync() in de webapp verstuurt.
    const SYNC_WEBAPP: &str = "SYNC|754|360,0,0,0,0,0,4|540,28,42,56,68,20,8|660,0,48,62,82,28,16|1020,0,16,40,84,54,28|1320,0,10,10,70,48,32|1380,0,0,0,0,0,4|LABELS,UV,Deep Blue,Blue,White,Hyper Red,IR";

    fn sync_parts() -> (u16, Setpoints, Option<Labels>) {
        match parse(SYNC_WEBAPP).unwrap() {
            Command::Sync { time_min, setpoints, labels } => (time_min, setpoints, labels),
            other => panic!("verwacht Sync, kreeg {other:?}"),
        }
    }

    #[test]
    fn sync_van_webapp() {
        let (time_min, setpoints, labels) = sync_parts();
        assert_eq!(time_min, 754);
        assert_eq!(setpoints.len(), 6);
        assert_eq!(setpoints[1], Setpoint { time_min: 540, duty: [28.0, 42.0, 56.0, 68.0, 20.0, 8.0] });
        let labels = labels.unwrap();
        assert_eq!(labels[1].as_str(), "Deep Blue");
        assert_eq!(labels[5].as_str(), "IR");
    }

    #[test]
    fn sync_fouten() {
        assert_eq!(parse("SYNC|1440|0,0,0,0,0,0,0"), Err(ParseError::BadTime));
        assert_eq!(parse("SYNC|10|0,0,0,0,0,0,101"), Err(ParseError::BadSetpoint));
        assert_eq!(parse("SYNC|10|0,0,0,0,0,0"), Err(ParseError::BadSetpoint));
        assert_eq!(parse("SYNC|10|LABELS,a"), Err(ParseError::NoSetpoints));
    }

    #[test]
    fn overige_commandos() {
        assert_eq!(parse("READ\r"), Ok(Command::Read));
        assert_eq!(parse("SENSOR_READ"), Ok(Command::SensorRead));
        assert_eq!(parse("SENSOR_SET|gain=16"), Ok(Command::SensorSet { key: "gain", value: 16.0 }));
        assert_eq!(parse("I2C_CONFIG|400"), Ok(Command::I2cConfig { khz: 400 }));
        assert_eq!(parse("I2C_CONFIG|300"), Err(ParseError::BadValue));
        assert_eq!(parse("CALIBRATE"), Ok(Command::Calibrate));
        assert_eq!(parse("HELP"), Err(ParseError::UnknownCommand));
    }

    #[test]
    fn state_in_webapp_formaat() {
        let (_, setpoints, labels) = sync_parts();
        let mut s = Line::new();
        write_state(&mut s, 754, &setpoints, &labels.unwrap()).unwrap();
        assert!(s.starts_with("STATE|TIME,754|360,0.0,0.0,0.0,0.0,0.0,4.0|540,28.0,"));
        assert!(s.ends_with("|LABELS,UV,Deep Blue,Blue,White,Hyper Red,IR"));
        let mut e = Line::new();
        write_state(&mut e, 5, &[], &empty_labels()).unwrap();
        assert_eq!(e.as_str(), "EMPTY|TIME,5");
    }

    #[test]
    fn sensorregels_zoals_de_mock() {
        let mut s = Line::new();
        write_sensor_info(&mut s, "AS7341", true).unwrap();
        assert!(s.starts_with("SENSOR_INFO|AS7341|11|1|F1,415,26|F2,445,30|"));
        assert!(s.ends_with("|Clear,,|NIR,910,60|Flicker,,"));
        let mut s = Line::new();
        write_sensor_settings(&mut s, &SensorSettings::default()).unwrap();
        assert_eq!(
            s.as_str(),
            "SENSOR_SETTINGS|gain,enum,0.5,1,2,4,8,16,32,64,128,256,512,8|integration_time_ms,number,1,1000,1,50|led_enabled,enum,0,1,0|led_current_ma,number,4,258,2,12|daylight_compensation,enum,0,1,1"
        );
        let mut s = Line::new();
        write_duty(&mut s, &[0.0, 50.5, 100.0, 1.25, 0.0, 33.333]).unwrap();
        assert_eq!(s.as_str(), "DUTY|0.0,50.5,100.0,1.2,0.0,33.3");
    }

    #[test]
    fn kalibratieregel_per_kanaal() {
        let mut cal = Calibration::zero();
        cal.m[0][1] = 0.0125;
        cal.m[9][1] = 0.000_003_5;
        let mut s = Line::new();
        write_cal_line(&mut s, &cal, 1).unwrap();
        assert_eq!(s.as_str(), "SENSOR_CAL|2|1.25e-2,0e0,0e0,0e0,0e0,0e0,0e0,0e0,0e0,3.5e-6");
        let mut out = Line::new();
        write_band_line(&mut out, "SENSOR_OUTPUT", &[0.0, 19.95, 100.0, 0.0, 0.0, 0.0]).unwrap();
        assert!(out.starts_with("SENSOR_OUTPUT|0.000000,19.950001,100.000000,"));
    }
}
