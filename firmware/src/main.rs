//! BioLights PWM-controller firmware (RP2040, Embassy).
//!
//! Hardware (overgenomen uit de oude C++-firmware):
//! - 6 PWM-kanalen op GP1..GP6, 25 kHz
//! - AS7341 spectraalsensor op I2C0: GP8 = SDA, GP9 = SCL, interne pull-ups aan
//! - USB CDC-serial naar de webapp (tekstprotocol, zie biolights-core/protocol.rs)
//!
//! Regeling: de setpoints zijn de *wenswaarde*: hoeveel licht de plant per
//! kanaal moet krijgen, daglicht inbegrepen. Zonder sensor of kalibratie volgen
//! de lampen de setpoints. Met sensor + kalibratie (`CALIBRATE`) schat de
//! firmware het daglicht (gemeten - lamp) en vullen de lampen alleen het tekort
//! aan; een kanaal brandt nooit feller dan zijn wenswaarde (zie core/control.rs).
//!
//! Taken:
//! - `light_task`:   elke seconde wenswaarde + daglicht -> PWM; elk kwartier de klok opslaan
//! - `sensor_task`:  AS7341 meten (elke 2 s tijdens regelen), kalibreren, instellen
//! - `rx_task`:      regels van USB lezen en commando's afhandelen
//! - `tx_task`:      uitgaande regels naar USB schrijven
//! - `storage_task`: alle flash-schrijfacties (config en klok-logboek)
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
use biolights_core::control::{self, BandVec, Calibration};
use biolights_core::protocol::{self, Command, LINE_LEN, Line, ParseError};
use biolights_core::sensor::{GAINS, SensorSettings, SetError};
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

use as7341::{As7341, Measurement, SensorError, with_flicker};
use storage::ConfigFlash;

bind_interrupts!(struct Irqs {
    USBCTRL_IRQ => rp_usb::InterruptHandler<USB>;
    I2C0_IRQ => i2c::InterruptHandler<I2C0>;
});

const VERSION: &str = env!("CARGO_PKG_VERSION");
const PWM_FREQ_HZ: u32 = 25_000;
const WATCHDOG_TIMEOUT: Duration = Duration::from_secs(5);
const SENSOR_TIMEOUT: Duration = Duration::from_secs(5);
/// Meetinterval van de regelkring.
const CONTROL_PERIOD: Duration = Duration::from_secs(2);
/// Oudere daglichtschattingen worden genegeerd (sensor weg -> setpoints volgen).
const DAYLIGHT_MAX_AGE: Duration = Duration::from_secs(10);
/// Gewicht van een nieuwe daglichtmeting in het voortschrijdend gemiddelde.
const DAYLIGHT_SMOOTHING: f32 = 0.5;
/// Wachttijd na het omzetten van de lampen tijdens kalibratie.
const CAL_SETTLE: Duration = Duration::from_millis(300);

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
    /// Werkelijk uitgestuurde duty per kanaal.
    output: [f32; CHANNELS],
    /// Laatste daglichtschatting en wanneer die gemeten is.
    daylight: Option<(BandVec, Instant)>,
    /// Tijdens kalibratie: vaste lampstand, buiten schema en regeling om.
    override_duty: Option<[f32; CHANNELS]>,
}

impl Shared {
    /// Wenswaarde volgens schema en klok.
    fn target(&self) -> [f32; CHANNELS] {
        schedule::duty_at(&self.config.setpoints, self.clock.minute_of_day())
    }

    fn fresh_daylight(&self) -> Option<&BandVec> {
        self.daylight.as_ref().filter(|(_, at)| at.elapsed() < DAYLIGHT_MAX_AGE).map(|(a, _)| a)
    }

    /// Kalibratie als de regeling aan staat, anders `None`.
    fn regulating_calibration(&self) -> Option<&Calibration> {
        self.config.calibration.as_ref().filter(|_| self.config.sensor.daylight_compensation)
    }

    /// Wat de lampen nu moeten doen (zonder ramp).
    fn goal(&self) -> [f32; CHANNELS] {
        let target = self.target();
        match (self.regulating_calibration(), self.fresh_daylight()) {
            (Some(cal), Some(daylight)) => control::solve(cal, &target, daylight),
            _ => target,
        }
    }

    fn mode(&self) -> &'static str {
        match (self.regulating_calibration(), self.fresh_daylight()) {
            (Some(_), Some(_)) => "daylight",
            (Some(_), None) => "schedule_no_sensor",
            _ if self.config.calibration.is_none() => "schedule_uncalibrated",
            _ => "schedule",
        }
    }
}

static SHARED: Mutex<CriticalSectionRawMutex, RefCell<Option<Shared>>> = Mutex::new(RefCell::new(None));

fn with_shared<R>(f: impl FnOnce(&mut Shared) -> R) -> R {
    SHARED.lock(|s| f(s.borrow_mut().as_mut().expect("SHARED niet geïnitialiseerd")))
}

/// Uitgaande regels; producenten blokkeren nooit (bij vol of geen host: weg).
/// Ruim genoeg voor één sensorrapport (13 regels) zonder dat de USB-taak tussendoor leegt.
static TX: Channel<CriticalSectionRawMutex, Line, 16> = Channel::new();
/// Opdrachten voor de sensortaak.
static SENSOR: Channel<CriticalSectionRawMutex, SensorCmd, 4> = Channel::new();
/// Schema of lampstand gewijzigd: PWM direct bijwerken.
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
    /// SENSOR_READ: meten en de SENSOR_*-regels terugsturen.
    Read,
    /// Instellingen of I2C-snelheid gewijzigd: direct toepassen.
    Apply,
    /// CALIBRATE: respons van elk lampkanaal meten.
    Calibrate,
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

    SHARED.lock(|s| {
        *s.borrow_mut() =
            Some(Shared { config, clock, output: [0.0; CHANNELS], daylight: None, override_duty: None })
    });

    // PWM eerst, zodat de lamp na stroomuitval meteen weer brandt
    let leds = Leds::new(p.PWM_SLICE0, p.PWM_SLICE1, p.PWM_SLICE2, p.PWM_SLICE3, p.PIN_1, p.PIN_2, p.PIN_3, p.PIN_4, p.PIN_5, p.PIN_6);

    let mut watchdog = Watchdog::new(p.WATCHDOG);
    watchdog.start(WATCHDOG_TIMEOUT);

    // I2C0 op GP9 (SCL) / GP8 (SDA)
    let i2c = I2c::new_async(p.I2C0, p.PIN_9, p.PIN_8, Irqs, i2c_config(i2c_khz));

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

fn i2c_config(khz: u16) -> i2c::Config {
    let mut cfg = i2c::Config::default();
    cfg.frequency = khz as u32 * 1000;
    cfg.sda_pullup = true;
    cfg.scl_pullup = true;
    cfg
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

#[embassy_executor::task]
async fn light_task(mut leds: Leds, mut watchdog: Watchdog) {
    let mut ticker = Ticker::every(Duration::from_secs(1));
    let mut last_quarter: Option<u16> = None;
    loop {
        let (output, minute, has_schedule) = with_shared(|s| {
            s.output = match s.override_duty {
                Some(fixed) => fixed,
                // Geleidelijk naar het doel, zodat een wolk geen knipperende lamp geeft
                None => control::ramp(&s.output, &s.goal(), control::MAX_STEP_PER_S),
            };
            (s.output, s.clock.whole_minute(), s.config.has_schedule())
        });
        leds.set(&output);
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
            // Zoals de originele firmware: STATE (of EMPTY), en bij een schema ook
            // DUTY: de werkelijk uitgestuurde waarden (na daglichtcompensatie).
            let mut state = Line::new();
            let mut duty = Line::new();
            with_shared(|s| {
                let now = s.clock.whole_minute();
                let _ = protocol::write_state(&mut state, now, &s.config.setpoints, &s.config.labels);
                if s.config.has_schedule() {
                    let _ = protocol::write_duty(&mut duty, &s.output);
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
        Command::Calibrate => {
            if SENSOR.try_send(SensorCmd::Calibrate).is_err() {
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

/// Meten met automatische gain en time-out. Bij een fout wordt de driver
/// opnieuw geïnitialiseerd bij de volgende poging.
async fn measure(sensor: &mut As7341, settings: &SensorSettings, gain_idx: &mut u8) -> Result<Measurement, SensorError> {
    match with_timeout(SENSOR_TIMEOUT, sensor.measure_auto(settings, gain_idx)).await {
        Ok(r) => r,
        Err(_) => {
            sensor.invalidate();
            Err(SensorError::Timeout)
        }
    }
}

/// Meten en de daglichtschatting bijwerken (alleen met kalibratie).
async fn measure_and_update(sensor: &mut As7341, settings: &SensorSettings, gain_idx: &mut u8) -> Result<Measurement, SensorError> {
    let result = measure(sensor, settings, gain_idx).await;
    with_shared(|s| match (&result, s.config.calibration) {
        (Ok(m), Some(cal)) if s.override_duty.is_none() => {
            let new = control::ambient(&cal, &m.bands, &s.output);
            let smoothed = control::smooth(s.fresh_daylight(), &new, DAYLIGHT_SMOOTHING);
            s.daylight = Some((smoothed, Instant::now()));
        }
        (Err(_), _) => s.daylight = None,
        _ => {}
    });
    result
}

/// Lampen vast zetten (of `None`: terug naar schema/regeling) en laten uitwerken.
async fn set_override(duty: Option<[f32; CHANNELS]>) {
    with_shared(|s| s.override_duty = duty);
    SCHEDULE_CHANGED.signal(());
    if duty.is_some() {
        Timer::after(CAL_SETTLE).await;
    }
}

/// Kalibratie: per kanaal meten met alles uit en met alleen dat kanaal op
/// 100%. Het verschil is de respons van de sensor op dat kanaal; stabiel
/// daglicht valt daarbij weg, dus het hoeft niet donker te zijn.
async fn calibrate(sensor: &mut As7341, settings: &SensorSettings, gain_idx: &mut u8) {
    send_str("CAL|START");
    let mut cal = Calibration::zero();
    for c in 0..CHANNELS {
        set_override(Some([0.0; CHANNELS])).await;
        let off = measure(sensor, settings, gain_idx).await;
        let mut on_duty = [0.0; CHANNELS];
        on_duty[c] = 100.0;
        set_override(Some(on_duty)).await;
        let on = measure(sensor, settings, gain_idx).await;
        match (off, on) {
            (Ok(off), Ok(on)) => {
                cal.set_channel(c, &off.bands, &on.bands, 100.0);
                let response: f32 = (0..control::BANDS).map(|b| cal.m[b][c]).sum();
                let mut l = Line::new();
                let _ = write!(l, "CAL|CH|{}|{response:.6}", c + 1);
                send(l);
            }
            (Err(e), _) | (_, Err(e)) => {
                set_override(None).await;
                let mut l = Line::new();
                let _ = write!(l, "ERR|calibration failed: sensor {}", e.as_str());
                send(l);
                return;
            }
        }
    }
    set_override(None).await;

    if !cal.is_usable() {
        send_err("calibration failed: the sensor does not see the lamp");
        return;
    }
    with_shared(|s| {
        s.config.calibration = Some(cal);
        s.daylight = None;
    });
    STORE.send(StoreReq::Config).await;
    let mut l = Line::new();
    let _ = l.push_str("CAL|OK|measurable");
    for m in cal.measurable() {
        let _ = write!(l, ",{}", m as u8);
    }
    send(l);
}

/// Antwoord op SENSOR_READ: meting, en met kalibratie ook lamp en wenswaarde
/// in dezelfde eenheden, zodat de webapp gemeten/lamp/daglicht/doel kan tekenen.
fn report(result: &Result<Measurement, SensorError>, settings: &SensorSettings, i2c_khz: u16) {
    let mut l = Line::new();
    let _ = protocol::write_sensor_info(&mut l, "AS7341", result.is_ok());
    send(l);
    let mut l = Line::new();
    let _ = protocol::write_sensor_settings(&mut l, settings);
    send(l);

    let (cal, output, target, mode) =
        with_shared(|s| (s.config.calibration, s.output, s.target(), s.mode()));

    let mut dbg = Line::new();
    match result {
        Ok(m) => {
            let mut l = Line::new();
            let _ = protocol::write_band_line(&mut l, "SENSOR_DATA", &m.with_flicker());
            send(l);

            if let Some(cal) = cal {
                let mut l = Line::new();
                let _ = protocol::write_band_line(&mut l, "SENSOR_LAMP", &with_flicker(&cal.lamp(&output)));
                send(l);
                let mut l = Line::new();
                let _ = protocol::write_band_line(&mut l, "SENSOR_TARGET", &with_flicker(&cal.lamp(&target)));
                send(l);
            }
            let _ = write!(
                dbg,
                "SENSOR_DEBUG_INFO|mode={mode}|gain_used={}|saturated={}|chip_id=0x{:02X}|i2c_khz={i2c_khz}|atime={}|astep={}|output=",
                GAINS[m.gain_idx as usize],
                m.saturated as u8,
                m.chip_id,
                m.timing.atime,
                m.timing.astep,
            );
            for (i, d) in output.iter().enumerate() {
                let _ = write!(dbg, "{}{d:.1}", if i > 0 { "/" } else { "" });
            }
        }
        Err(e) => {
            let _ = write!(dbg, "SENSOR_DEBUG_INFO|error={}|i2c_khz={i2c_khz}", e.as_str());
            if let SensorError::WrongId(id) = e {
                let _ = write!(dbg, "|chip_id=0x{id:02X}");
            }
        }
    }

    // Werkelijke lampstand en (indien aanwezig) de kalibratie, ook zonder sensor:
    // daarmee tekent de webapp het gecompenseerde spectrum.
    let mut l = Line::new();
    let _ = protocol::write_band_line(&mut l, "SENSOR_OUTPUT", &output);
    send(l);
    if let Some(cal) = cal {
        for c in 0..CHANNELS {
            let mut l = Line::new();
            let _ = protocol::write_cal_line(&mut l, &cal, c);
            send(l);
        }
    }
    send(dbg);
}

#[embassy_executor::task]
async fn sensor_task(mut sensor: As7341, mut current_khz: u16) {
    let mut gain_idx = with_shared(|s| s.config.sensor.gain_idx);
    loop {
        // Opdracht van de webapp, of (tijdens regelen) elke CONTROL_PERIOD een meting
        let cmd = match select(SENSOR.receive(), Timer::after(CONTROL_PERIOD)).await {
            Either::First(cmd) => Some(cmd),
            Either::Second(()) => None,
        };
        let (settings, khz, regulating) = with_shared(|s| {
            (s.config.sensor, s.config.i2c_khz, s.regulating_calibration().is_some())
        });

        if khz != current_khz {
            if sensor.i2c().set_config(&i2c_config(khz)).is_ok() {
                current_khz = khz;
            }
            sensor.invalidate();
        }

        match cmd {
            None if regulating => {
                let _ = measure_and_update(&mut sensor, &settings, &mut gain_idx).await;
            }
            None => {}
            Some(SensorCmd::Apply) => {
                gain_idx = settings.gain_idx;
                let _ = with_timeout(SENSOR_TIMEOUT, sensor.configure(&settings, gain_idx)).await;
            }
            Some(SensorCmd::Read) => {
                let result = measure_and_update(&mut sensor, &settings, &mut gain_idx).await;
                report(&result, &settings, current_khz);
            }
            Some(SensorCmd::Calibrate) => calibrate(&mut sensor, &settings, &mut gain_idx).await,
        }
    }
}
