//! Minimale async driver voor de ams AS7341 11-kanaals spectraalsensor.
//!
//! Registerwaarden en SMUX-tabellen komen overeen met de Adafruit_AS7341-
//! bibliotheek (setup_F1F4_Clear_NIR / setup_F5F8_Clear_NIR, readAllChannels).
//! Flicker-detectie is nog niet geïmplementeerd; die band rapporteert 0.

use biolights_core::sensor::SensorSettings;
use embassy_rp::i2c::{Async, Error as I2cError, I2c};
use embassy_rp::peripherals::I2C0;
use embassy_time::{Duration, Instant, Timer};

pub const ADDR: u16 = 0x39;
const CHIP_ID: u8 = 0x09;

const REG_CONFIG: u8 = 0x70; // bank 1 (0x60-0x74)
const REG_LED: u8 = 0x74; // bank 1
const REG_ENABLE: u8 = 0x80;
const REG_ATIME: u8 = 0x81;
const REG_WHOAMI: u8 = 0x92;
const REG_CH0_DATA_L: u8 = 0x95;
const REG_STATUS2: u8 = 0xA3;
const REG_CFG0: u8 = 0xA9;
const REG_CFG1: u8 = 0xAA;
const REG_CFG6: u8 = 0xAF;
const REG_ASTEP_L: u8 = 0xCA;

const ENABLE_PON: u8 = 1 << 0;
const ENABLE_SP_EN: u8 = 1 << 1;
const ENABLE_SMUXEN: u8 = 1 << 4;
const STATUS2_AVALID: u8 = 1 << 6;
const CFG0_REG_BANK: u8 = 1 << 4;
const CONFIG_LED_SEL: u8 = 1 << 3;
const SMUX_CMD_WRITE: u8 = 2 << 3;

/// SMUX: F1..F4 op ADC0..3, Clear op ADC4, NIR op ADC5.
const SMUX_F1_F4: [u8; 20] = [
    0x30, 0x01, 0x00, 0x00, 0x00, 0x42, 0x00, 0x00, 0x50, 0x00, //
    0x00, 0x00, 0x20, 0x04, 0x00, 0x30, 0x01, 0x50, 0x00, 0x06,
];
/// SMUX: F5..F8 op ADC0..3, Clear op ADC4, NIR op ADC5.
const SMUX_F5_F8: [u8; 20] = [
    0x00, 0x00, 0x00, 0x40, 0x02, 0x00, 0x10, 0x03, 0x50, 0x10, //
    0x03, 0x00, 0x00, 0x00, 0x24, 0x00, 0x00, 0x50, 0x00, 0x06,
];

/// Eén integratiestap (ASTEP) duurt 2,78 µs.
const ASTEP_US: f32 = 2.78;

#[derive(Debug, Clone, Copy)]
pub enum SensorError {
    /// Geen ACK op adres 0x39: sensor niet aangesloten of bus defect.
    NoAck,
    /// Er antwoordt iets op 0x39, maar het is geen AS7341.
    WrongId(u8),
    I2c,
    Timeout,
}

impl SensorError {
    pub fn as_str(&self) -> &'static str {
        match self {
            SensorError::NoAck => "no_ack",
            SensorError::WrongId(_) => "wrong_id",
            SensorError::I2c => "i2c_error",
            SensorError::Timeout => "timeout",
        }
    }
}

impl From<I2cError> for SensorError {
    fn from(e: I2cError) -> Self {
        match e {
            I2cError::Abort(_) => SensorError::NoAck,
            _ => SensorError::I2c,
        }
    }
}

/// Integratietijd omgezet naar ATIME/ASTEP.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Timing {
    pub atime: u8,
    pub astep: u16,
}

impl Timing {
    pub fn from_ms(ms: u16) -> Self {
        let steps = ((ms as f32 * 1000.0 / ASTEP_US) as u32).max(1);
        let atime = ((steps - 1) / 65_535).min(255);
        let astep = (steps / (atime + 1)).clamp(1, 65_535) - 1;
        Timing { atime: atime as u8, astep: astep as u16 }
    }

    /// Hoogste ADC-telling bij deze integratietijd (verzadiging).
    pub fn full_scale(&self) -> u32 {
        ((self.atime as u32 + 1) * (self.astep as u32 + 1)).min(65_535)
    }

    pub fn duration(&self) -> Duration {
        let us = (self.atime as f32 + 1.0) * (self.astep as f32 + 1.0) * ASTEP_US;
        Duration::from_micros(us as u64)
    }
}

pub struct Measurement {
    /// F1..F8, Clear, NIR, Flicker; genormaliseerd op volle schaal (0..1).
    pub bands: [f32; 11],
    pub timing: Timing,
    pub chip_id: u8,
}

pub struct As7341 {
    i2c: I2c<'static, I2C0, Async>,
    chip_id: Option<u8>,
}

impl As7341 {
    pub fn new(i2c: I2c<'static, I2C0, Async>) -> Self {
        Self { i2c, chip_id: None }
    }

    pub fn i2c(&mut self) -> &mut I2c<'static, I2C0, Async> {
        &mut self.i2c
    }

    /// Na een busfout of snelheidswissel opnieuw initialiseren.
    pub fn invalidate(&mut self) {
        self.chip_id = None;
    }

    async fn write(&mut self, reg: u8, val: u8) -> Result<(), SensorError> {
        Ok(self.i2c.write_async(ADDR, [reg, val]).await?)
    }

    async fn read(&mut self, reg: u8) -> Result<u8, SensorError> {
        let mut b = [0u8];
        self.i2c.write_read_async(ADDR, [reg], &mut b).await?;
        Ok(b[0])
    }

    async fn modify(&mut self, reg: u8, mask: u8, bits: u8) -> Result<(), SensorError> {
        let v = self.read(reg).await?;
        self.write(reg, (v & !mask) | (bits & mask)).await
    }

    async fn ensure_init(&mut self) -> Result<u8, SensorError> {
        if let Some(id) = self.chip_id {
            return Ok(id);
        }
        let id = self.read(REG_WHOAMI).await?;
        if id & 0xFC != CHIP_ID << 2 {
            return Err(SensorError::WrongId(id));
        }
        self.write(REG_ENABLE, ENABLE_PON).await?;
        self.chip_id = Some(id);
        Ok(id)
    }

    /// Zet gain, integratietijd en LED volgens de instellingen.
    pub async fn configure(&mut self, s: &SensorSettings) -> Result<Timing, SensorError> {
        let r = self.configure_inner(s).await;
        if r.is_err() {
            self.invalidate();
        }
        r
    }

    async fn configure_inner(&mut self, s: &SensorSettings) -> Result<Timing, SensorError> {
        self.ensure_init().await?;
        self.write(REG_CFG1, s.gain_idx & 0x1F).await?;
        let t = Timing::from_ms(s.integration_ms);
        self.write(REG_ATIME, t.atime).await?;
        self.i2c.write_async(ADDR, [REG_ASTEP_L, t.astep as u8, (t.astep >> 8) as u8]).await?;

        // LED-registers zitten in bank 0x60-0x74
        self.modify(REG_CFG0, CFG0_REG_BANK, CFG0_REG_BANK).await?;
        let led_on = if s.led_enabled { 0xFF } else { 0 };
        let drive = ((s.led_current_ma.saturating_sub(4)) / 2).min(127) as u8;
        let r = async {
            self.modify(REG_CONFIG, CONFIG_LED_SEL, led_on).await?;
            self.write(REG_LED, (led_on & 0x80) | drive).await
        }
        .await;
        self.modify(REG_CFG0, CFG0_REG_BANK, 0).await?;
        r?;
        Ok(t)
    }

    /// Volledige meting: twee SMUX-passes (F1-F4 en F5-F8), elk met Clear en NIR.
    pub async fn measure(&mut self, s: &SensorSettings) -> Result<Measurement, SensorError> {
        let r = self.measure_inner(s).await;
        if r.is_err() {
            self.invalidate();
        }
        r
    }

    async fn measure_inner(&mut self, s: &SensorSettings) -> Result<Measurement, SensorError> {
        let timing = self.configure_inner(s).await?;
        let low = self.read_pass(&SMUX_F1_F4, timing).await?;
        let high = self.read_pass(&SMUX_F5_F8, timing).await?;
        let fs = timing.full_scale() as f32;
        let n = |raw: u16| (raw as f32 / fs).min(1.0);
        let bands = [
            n(low[0]),
            n(low[1]),
            n(low[2]),
            n(low[3]),
            n(high[0]),
            n(high[1]),
            n(high[2]),
            n(high[3]),
            n(high[4]), // Clear
            n(high[5]), // NIR
            0.0,        // Flicker: nog niet geïmplementeerd
        ];
        Ok(Measurement { bands, timing, chip_id: self.chip_id.unwrap_or(0) })
    }

    async fn read_pass(&mut self, smux: &[u8; 20], timing: Timing) -> Result<[u16; 6], SensorError> {
        self.modify(REG_ENABLE, ENABLE_SP_EN, 0).await?;
        self.modify(REG_CFG6, 0b11 << 3, SMUX_CMD_WRITE).await?;
        for (reg, val) in smux.iter().enumerate() {
            self.write(reg as u8, *val).await?;
        }
        self.modify(REG_ENABLE, ENABLE_SMUXEN, ENABLE_SMUXEN).await?;
        self.wait_for(REG_ENABLE, ENABLE_SMUXEN, false, Duration::from_millis(1000)).await?;

        self.modify(REG_ENABLE, ENABLE_SP_EN, ENABLE_SP_EN).await?;
        let limit = timing.duration() * 2 + Duration::from_millis(200);
        self.wait_for(REG_STATUS2, STATUS2_AVALID, true, limit).await?;

        let mut raw = [0u8; 12];
        self.i2c.write_read_async(ADDR, [REG_CH0_DATA_L], &mut raw).await?;
        let mut out = [0u16; 6];
        for (i, o) in out.iter_mut().enumerate() {
            *o = u16::from_le_bytes([raw[2 * i], raw[2 * i + 1]]);
        }
        Ok(out)
    }

    async fn wait_for(&mut self, reg: u8, mask: u8, set: bool, limit: Duration) -> Result<(), SensorError> {
        let deadline = Instant::now() + limit;
        loop {
            if (self.read(reg).await? & mask != 0) == set {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(SensorError::Timeout);
            }
            Timer::after_millis(1).await;
        }
    }
}
