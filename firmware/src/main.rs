//! BioLights PWM-controller firmware (RP2040, Embassy).
//!
//! Hardware (overgenomen uit de oude C++-firmware):
//! - 6 PWM-kanalen op GP1..GP6, 25 kHz
//! - AS7341 spectraalsensor op I2C0: GP8 = SDA, GP9 = SCL, interne pull-ups aan
//! - USB CDC-serial naar de webapp (tekstprotocol, zie biolights-core/protocol.rs)
//!
//! Taken:
//! - `light_task`:   elke seconde schema interpoleren -> PWM; elk kwartier de klok opslaan
//! - `rx_task`:      regels van USB lezen en commando's afhandelen
//! - `tx_task`:      uitgaande regels naar USB schrijven
//! - `storage_task`: alle flash-schrijfacties (config en klok-logboek)
//! - `sensor_task`:  AS7341 uitlezen/instellen
//! - `usb_task`:     de USB-stack zelf
//!
//! Klok: de RP2040 heeft geen RTC met batterij. Net als de originele firmware
//! wordt de tijd elk kwartier opgeslagen en na een stroomonderbreking vanaf
//! daar hervat (de klok loopt dan achter met de duur van de onderbreking,
//! tot de webapp opnieuw synchroniseert).

#![no_std]
#![no_main]

mod as7341;
mod storage;

use core::cell::RefCell;
use core::fmt::Write as _;

use biolights_core::config::Config;
use biolights_core::protocol::{self, Command, LINE_LEN, Line, ParseError};
use biolights_core::sensor::SetError;
use biolights_core::{CHANNELS, clocklog, schedule};
use embassy_embedded_hal::SetConfig;
use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_rp::bind_interrupts;
use embassy_rp::flash::Flash;
use embassy_rp::i2c::{self, I2c};
use embassy_rp::peripherals::{I2C0, USB};
use embassy_rp::pwm::{self, Pwm};
use embassy_rp::usb::{self as rp_usb, Driver};
use embassy_rp::watchdog::Watchdog;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Ticker, Timer, with_timeout};
use embassy_usb::class::cdc_acm::{self, CdcAcmClass, Receiver, Sender};
use embassy_usb::driver::EndpointError;
use heapless::Vec;
use panic_reset as _;
use static_cell::StaticCell;

use as7341::As7341;
use storage::ConfigFlash;

bind_interrupts!(struct Irqs {
    USBCTRL_IRQ => rp_usb::InterruptHandler<USB>;
    I2C0_IRQ => i2c::InterruptHandler<I2C0>;
});

const VERSION: &str = env!("CARGO_PKG_VERSION");
const PWM_FREQ_HZ: u32 = 25_000;
const WATCHDOG_TIMEOUT: Duration = Duration::from_secs(5);
const SENSOR_TIMEOUT: Duration = Duration::from_secs(5);

type UsbDriver = Driver<'static, USB>;

// ---------------------------------------------------------------- gedeelde staat

/// Klok zonder RTC: minuut-van-de-dag = tijd bij `epoch` + verstreken tijd.
#[derive(Clone, Copy)]
struct Clock {
    epoch: Instant,
    epoch_min: u16,
}

impl Clock {
    fn new(minute_of_day: u16) -> Self {
        Self { epoch: Instant::now(), epoch_min: minute_of_day }
    }

    fn minute_of_day(&self) -> f32 {
        let secs = Instant::now().duration_since(self.epoch).as_secs();
        ((self.epoch_min as u64 * 60 + secs) % 86_400) as f32 / 60.0
    }

    fn whole_minute(&self) -> u16 {
        self.minute_of_day() as u16
    }
}

struct Shared {
    config: Config,
    clock: Clock,
}

static SHARED: Mutex<CriticalSectionRawMutex, RefCell<Option<Shared>>> = Mutex::new(RefCell::new(None));

fn with_shared<R>(f: impl FnOnce(&mut Shared) -> R) -> R {
    SHARED.lock(|s| f(s.borrow_mut().as_mut().expect("SHARED niet geïnitialiseerd")))
}

/// Uitgaande regels; producenten blokkeren nooit (bij vol of geen host: weg).
static TX: Channel<CriticalSectionRawMutex, Line, 6> = Channel::new();
/// Opdrachten voor de sensortaak.
static SENSOR: Channel<CriticalSectionRawMutex, SensorCmd, 4> = Channel::new();
/// Schema gewijzigd: PWM direct bijwerken.
static SCHEDULE_CHANGED: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// Schrijfopdrachten voor de flash (alleen `storage_task` raakt de flash aan).
static STORE: Channel<CriticalSectionRawMutex, StoreReq, 4> = Channel::new();
/// Resultaat van de laatste `StoreReq::Config`.
static STORE_RESULT: Signal<CriticalSectionRawMutex, bool> = Signal::new();

enum StoreReq {
    /// Huidige config (uit SHARED) wegschrijven; resultaat via STORE_RESULT.
    Config,
    /// Klokrecord toevoegen aan het logboek.
    Clock(u16),
}

enum SensorCmd {
    /// SENSOR_READ: meten en SENSOR_INFO/SETTINGS/DATA terugsturen.
    Read,
    /// Instellingen of I2C-snelheid gewijzigd: direct toepassen.
    Apply,
}

fn send(line: Line) {
    let _ = TX.try_send(line);
}

fn send_str(s: &str) {
    let mut l = Line::new();
    let _ = l.push_str(s);
    send(l);
}

fn send_err(msg: &str) {
    let mut l = Line::new();
    let _ = write!(l, "ERR|{msg}");
    send(l);
}

// ---------------------------------------------------------------- main

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let p = embassy_rp::init(Default::default());

    // Config uit flash (of standaard bij een nieuwe/lege chip)
    let mut flash: ConfigFlash = Flash::new_blocking(p.FLASH);
    let config = storage::load(&mut flash).unwrap_or_default();
    // Tijd: laatste kwartier-record, anders de tijd van de laatste SYNC, anders 00:00
    let start_min = storage::load_clock(&mut flash).unwrap_or(config.synced_time_min);
    let clock = Clock::new(start_min);
    let i2c_khz = config.i2c_khz;

    // Uniek serienummer uit de flash-chip, zodat meerdere lampen te onderscheiden zijn
    static SERIAL: StaticCell<heapless::String<16>> = StaticCell::new();
    let serial = SERIAL.init(heapless::String::new());
    let mut uid = [0u8; 8];
    if flash.blocking_unique_id(&mut uid).is_ok() {
        for b in uid {
            let _ = write!(serial, "{b:02X}");
        }
    } else {
        let _ = serial.push_str("0000000000000000");
    }

    SHARED.lock(|s| *s.borrow_mut() = Some(Shared { config, clock }));

    // PWM eerst, zodat de lamp na stroomuitval meteen weer brandt
    let leds = Leds::new(p.PWM_SLICE0, p.PWM_SLICE1, p.PWM_SLICE2, p.PWM_SLICE3, p.PIN_1, p.PIN_2, p.PIN_3, p.PIN_4, p.PIN_5, p.PIN_6);

    let mut watchdog = Watchdog::new(p.WATCHDOG);
    watchdog.start(WATCHDOG_TIMEOUT);

    // I2C0 op GP9 (SCL) / GP8 (SDA)
    let mut i2c_cfg = i2c::Config::default();
    i2c_cfg.frequency = i2c_khz as u32 * 1000;
    i2c_cfg.sda_pullup = true;
    i2c_cfg.scl_pullup = true;
    let i2c = I2c::new_async(p.I2C0, p.PIN_9, p.PIN_8, Irqs, i2c_cfg);

    // USB CDC-serial
    let driver = Driver::new(p.USB, Irqs);
    let mut usb_cfg = embassy_usb::Config::new(0x2E8A, 0x000A); // Raspberry Pi / Pico CDC
    usb_cfg.manufacturer = Some("Ketten");
    usb_cfg.product = Some("BioLights PWM Controller");
    usb_cfg.serial_number = Some(serial.as_str());
    usb_cfg.max_power = 100;
    usb_cfg.max_packet_size_0 = 64;

    static CONFIG_DESC: StaticCell<[u8; 256]> = StaticCell::new();
    static BOS_DESC: StaticCell<[u8; 256]> = StaticCell::new();
    static CONTROL_BUF: StaticCell<[u8; 64]> = StaticCell::new();
    static CDC_STATE: StaticCell<cdc_acm::State> = StaticCell::new();
    let mut builder = embassy_usb::Builder::new(
        driver,
        usb_cfg,
        CONFIG_DESC.init([0; 256]),
        BOS_DESC.init([0; 256]),
        &mut [],
        CONTROL_BUF.init([0; 64]),
    );
    let class = CdcAcmClass::new(&mut builder, CDC_STATE.init(cdc_acm::State::new()), 64);
    let usb = builder.build();
    let (sender, receiver) = class.split();

    spawner.spawn(usb_task(usb).unwrap());
    spawner.spawn(tx_task(sender).unwrap());
    spawner.spawn(rx_task(receiver).unwrap());
    spawner.spawn(storage_task(flash).unwrap());
    spawner.spawn(sensor_task(As7341::new(i2c), i2c_khz).unwrap());
    spawner.spawn(light_task(leds, watchdog).unwrap());
}

// ---------------------------------------------------------------- PWM

/// GP1 = slice 0 B, GP2/GP3 = slice 1 A/B, GP4/GP5 = slice 2 A/B, GP6 = slice 3 A.
struct Leds {
    slices: [Pwm<'static>; 4],
    configs: [pwm::Config; 4],
    top: u16,
}

impl Leds {
    #[allow(clippy::too_many_arguments)]
    fn new(
        s0: embassy_rp::Peri<'static, embassy_rp::peripherals::PWM_SLICE0>,
        s1: embassy_rp::Peri<'static, embassy_rp::peripherals::PWM_SLICE1>,
        s2: embassy_rp::Peri<'static, embassy_rp::peripherals::PWM_SLICE2>,
        s3: embassy_rp::Peri<'static, embassy_rp::peripherals::PWM_SLICE3>,
        gp1: embassy_rp::Peri<'static, embassy_rp::peripherals::PIN_1>,
        gp2: embassy_rp::Peri<'static, embassy_rp::peripherals::PIN_2>,
        gp3: embassy_rp::Peri<'static, embassy_rp::peripherals::PIN_3>,
        gp4: embassy_rp::Peri<'static, embassy_rp::peripherals::PIN_4>,
        gp5: embassy_rp::Peri<'static, embassy_rp::peripherals::PIN_5>,
        gp6: embassy_rp::Peri<'static, embassy_rp::peripherals::PIN_6>,
    ) -> Self {
        // 125 MHz / 25 kHz = 5000 tellen -> top 4999, deler 1 (zoals de C++-firmware)
        let top = (embassy_rp::clocks::clk_sys_freq() / PWM_FREQ_HZ - 1) as u16;
        let mut c = pwm::Config::default();
        c.top = top;
        c.compare_a = 0;
        c.compare_b = 0;
        let configs = [c.clone(), c.clone(), c.clone(), c];
        let slices = [
            Pwm::new_output_b(s0, gp1, configs[0].clone()),
            Pwm::new_output_ab(s1, gp2, gp3, configs[1].clone()),
            Pwm::new_output_ab(s2, gp4, gp5, configs[2].clone()),
            Pwm::new_output_a(s3, gp6, configs[3].clone()),
        ];
        Self { slices, configs, top }
    }

    fn compare(&self, percent: f32) -> u16 {
        // compare > top betekent continu hoog, dus 100% = top + 1
        let full = self.top as f32 + 1.0;
        (percent.clamp(0.0, 100.0) / 100.0 * full + 0.5) as u16
    }

    fn set(&mut self, duty: &[f32; CHANNELS]) {
        let c: [u16; CHANNELS] = core::array::from_fn(|i| self.compare(duty[i]));
        self.configs[0].compare_b = c[0];
        self.configs[1].compare_a = c[1];
        self.configs[1].compare_b = c[2];
        self.configs[2].compare_a = c[3];
        self.configs[2].compare_b = c[4];
        self.configs[3].compare_a = c[5];
        for (pwm, cfg) in self.slices.iter_mut().zip(self.configs.iter()) {
            pwm.set_config(cfg);
        }
    }
}

/// Huidige duty per kanaal volgens schema en klok.
fn current_duty(s: &Shared) -> [f32; CHANNELS] {
    schedule::duty_at(&s.config.setpoints, s.clock.minute_of_day())
}

#[embassy_executor::task]
async fn light_task(mut leds: Leds, mut watchdog: Watchdog) {
    let mut ticker = Ticker::every(Duration::from_secs(1));
    let mut last_quarter: Option<u16> = None;
    loop {
        let (duty, minute, has_schedule) =
            with_shared(|s| (current_duty(s), s.clock.whole_minute(), s.config.has_schedule()));
        leds.set(&duty);
        watchdog.feed(WATCHDOG_TIMEOUT);

        // Elk kwartier de klok vastleggen (zoals de originele firmware), zodat
        // de tijd een stroomonderbreking overleeft. Niet direct na het opstarten.
        let q = clocklog::quarter(minute);
        if last_quarter.is_some_and(|prev| prev != q) && has_schedule {
            let _ = STORE.try_send(StoreReq::Clock(minute));
        }
        last_quarter = Some(q);

        if let Either::Second(()) = select(ticker.next(), SCHEDULE_CHANGED.wait()).await {
            // Na een SYNC: SYNC heeft de klok zelf al opgeslagen
            last_quarter = None;
        }
    }
}

// ---------------------------------------------------------------- USB

#[embassy_executor::task]
async fn usb_task(mut usb: embassy_usb::UsbDevice<'static, UsbDriver>) -> ! {
    usb.run().await
}

async fn write_line(sender: &mut Sender<'static, UsbDriver>, line: &str) -> Result<(), EndpointError> {
    let mut buf = [0u8; LINE_LEN + 1];
    let n = line.len().min(LINE_LEN);
    buf[..n].copy_from_slice(&line.as_bytes()[..n]);
    buf[n] = b'\n';
    let data = &buf[..=n];
    for chunk in data.chunks(64) {
        sender.write_packet(chunk).await?;
    }
    if data.len() % 64 == 0 {
        sender.write_packet(&[]).await?; // zero-length packet sluit de transfer af
    }
    Ok(())
}

#[embassy_executor::task]
async fn tx_task(mut sender: Sender<'static, UsbDriver>) {
    loop {
        let line = TX.receive().await;
        // Poort niet open (DTR laag)? Dan leest niemand mee: regel weggooien.
        if !sender.dtr() {
            continue;
        }
        let _ = write_line(&mut sender, &line).await;
    }
}

#[embassy_executor::task]
async fn storage_task(mut flash: ConfigFlash) {
    loop {
        match STORE.receive().await {
            StoreReq::Config => {
                let cfg = with_shared(|s| s.config.clone());
                STORE_RESULT.signal(storage::save(&mut flash, &cfg).is_ok());
            }
            StoreReq::Clock(minute) => {
                let _ = storage::save_clock(&mut flash, minute);
            }
        }
    }
}

#[embassy_executor::task]
async fn rx_task(mut receiver: Receiver<'static, UsbDriver>) {
    let mut packet = [0u8; 64];
    let mut line: Vec<u8, LINE_LEN> = Vec::new();
    let mut overflow = false;
    loop {
        receiver.wait_connection().await;
        while let Ok(n) = receiver.read_packet(&mut packet).await {
            for &b in &packet[..n] {
                if b == b'\n' || b == b'\r' {
                    if overflow {
                        send_err("line too long");
                    } else if !line.is_empty() {
                        match core::str::from_utf8(&line) {
                            Ok(s) => handle_line(s).await,
                            Err(_) => send_err("invalid UTF-8"),
                        }
                    }
                    line.clear();
                    overflow = false;
                } else if line.push(b).is_err() {
                    overflow = true;
                }
            }
        }
        line.clear();
        overflow = false;
    }
}

async fn save_config() -> bool {
    STORE_RESULT.reset();
    STORE.send(StoreReq::Config).await;
    STORE_RESULT.wait().await
}

async fn handle_line(text: &str) {
    let cmd = match protocol::parse(text) {
        Ok(c) => c,
        Err(ParseError::Empty) => return,
        Err(e) => return send_err(e.as_str()),
    };
    match cmd {
        Command::Read => {
            // Zoals de originele firmware: STATE (of EMPTY), en bij een schema ook DUTY
            let mut state = Line::new();
            let mut duty = Line::new();
            with_shared(|s| {
                let now = s.clock.whole_minute();
                let _ = protocol::write_state(&mut state, now, &s.config.setpoints, &s.config.labels);
                if s.config.has_schedule() {
                    let _ = protocol::write_duty(&mut duty, &current_duty(s));
                }
            });
            send(state);
            if !duty.is_empty() {
                send(duty);
            }
        }
        Command::Sync { time_min, setpoints, labels } => {
            with_shared(|s| {
                s.config.setpoints = setpoints;
                if let Some(labels) = labels {
                    s.config.labels = labels;
                }
                s.config.synced_time_min = time_min;
                s.clock = Clock::new(time_min);
            });
            SCHEDULE_CHANGED.signal(());
            let _ = STORE.try_send(StoreReq::Clock(time_min));
            if save_config().await {
                send_str("ACK");
            } else {
                send_err("flash write failed");
            }
        }
        Command::SensorRead => {
            if SENSOR.try_send(SensorCmd::Read).is_err() {
                send_err("sensor busy");
            }
        }
        Command::SensorSet { key, value } => {
            let result = with_shared(|s| s.config.sensor.apply(key, value));
            match result {
                Ok(()) => {
                    if !save_config().await {
                        send_err("flash write failed");
                    }
                    let _ = SENSOR.try_send(SensorCmd::Apply);
                    let mut l = Line::new();
                    let settings = with_shared(|s| s.config.sensor);
                    let _ = protocol::write_sensor_settings(&mut l, &settings);
                    send(l);
                }
                Err(SetError::UnknownKey) => send_err("unknown sensor setting"),
                Err(SetError::InvalidValue) => send_err("invalid sensor value"),
            }
        }
        Command::I2cConfig { khz } => {
            with_shared(|s| s.config.i2c_khz = khz);
            let _ = SENSOR.try_send(SensorCmd::Apply);
            if save_config().await {
                let mut l = Line::new();
                let _ = write!(l, "OK|I2C_CONFIG|{khz}");
                send(l);
            } else {
                send_err("flash write failed");
            }
        }
        Command::Version => {
            let mut l = Line::new();
            let _ = write!(l, "VERSION|biolights-fw|{VERSION}|rust-embassy");
            send(l);
        }
        Command::Bootsel => {
            send_str("OK|BOOTSEL");
            Timer::after_millis(200).await; // laat het antwoord nog uitgaan
            embassy_rp::rom_data::reset_to_usb_boot(0, 0);
        }
    }
}

// ---------------------------------------------------------------- sensor

#[embassy_executor::task]
async fn sensor_task(mut sensor: As7341, mut current_khz: u16) {
    loop {
        let cmd = SENSOR.receive().await;
        let (settings, khz) = with_shared(|s| (s.config.sensor, s.config.i2c_khz));

        if khz != current_khz {
            let mut cfg = i2c::Config::default();
            cfg.frequency = khz as u32 * 1000;
            cfg.sda_pullup = true;
            cfg.scl_pullup = true;
            if sensor.i2c().set_config(&cfg).is_ok() {
                current_khz = khz;
            }
            sensor.invalidate();
        }

        match cmd {
            SensorCmd::Apply => {
                let _ = with_timeout(SENSOR_TIMEOUT, sensor.configure(&settings)).await;
            }
            SensorCmd::Read => {
                let result = match with_timeout(SENSOR_TIMEOUT, sensor.measure(&settings)).await {
                    Ok(r) => r,
                    Err(_) => {
                        sensor.invalidate();
                        Err(as7341::SensorError::Timeout)
                    }
                };

                let mut l = Line::new();
                let _ = protocol::write_sensor_info(&mut l, "AS7341", result.is_ok());
                send(l);
                let mut l = Line::new();
                let _ = protocol::write_sensor_settings(&mut l, &settings);
                send(l);

                let mut dbg = Line::new();
                match &result {
                    Ok(m) => {
                        let mut l = Line::new();
                        let _ = protocol::write_sensor_data(&mut l, &m.bands);
                        send(l);
                        let _ = write!(
                            dbg,
                            "SENSOR_DEBUG_INFO|chip_id=0x{:02X}|i2c_khz={}|atime={}|astep={}|full_scale={}",
                            m.chip_id,
                            current_khz,
                            m.timing.atime,
                            m.timing.astep,
                            m.timing.full_scale()
                        );
                    }
                    Err(e) => {
                        let _ = write!(dbg, "SENSOR_DEBUG_INFO|error={}|i2c_khz={}", e.as_str(), current_khz);
                        if let as7341::SensorError::WrongId(id) = e {
                            let _ = write!(dbg, "|chip_id=0x{id:02X}");
                        }
                    }
                }
                send(dbg);
            }
        }
    }
}
