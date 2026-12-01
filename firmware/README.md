# BioLights firmware (Rust / Embassy)

Firmware voor de BioLights 6-kanaals PWM-controller op een RP2040. Vervangt de
oorspronkelijke C++-firmware en praat **hetzelfde protocol**, zodat de webapp
(de rest van deze repo) ongewijzigd werkt. De build wordt gepubliceerd als
`../pwm_controller.uf2`: de "Download .uf2"-knop van de webapp.

## Hardware

| Functie | Pin | Details |
|---|---|---|
| PWM kanaal 1–6 | GP1–GP6 | 25 kHz, 5000 stappen (0,02%) |
| AS7341 SDA | GP8 | I2C0, interne pull-up aan |
| AS7341 SCL | GP9 | standaard 100 kHz (`I2C_CONFIG`) |
| USB | — | CDC-serial, VID:PID `2E8A:000A`, serienummer = flash-ID |

Flash-opslag (laatste 8 KB, gereserveerd in `memory.x`):

- `0x1FF000` config: schema, labels, sensorinstellingen, I2C-snelheid
  (magic `BLC1` + CRC32)
- `0x1FE000` klok-logboek: elk kwartier 4 bytes erbij; de sector wordt pas
  gewist als hij vol is (~10 dagen). De originele firmware wiste bij elke
  opslag de hele sector, wat de flash binnen enkele jaren zou slijten.

## Protocol (regels eindigen op `\n`)

| Commando | Antwoord |
|---|---|
| `READ` | `STATE\|TIME,<min>\|<t>,v1..v6\|...\|LABELS,l1..l6` + `DUTY\|v1..v6`, of `EMPTY\|TIME,<min>` |
| `SYNC\|<min>\|<t>,v1..v6\|...\|LABELS,...` | `ACK` (opgeslagen in flash) |
| `SENSOR_READ` | `SENSOR_INFO`, `SENSOR_SETTINGS`, `SENSOR_DATA`, na kalibratie `SENSOR_LAMP` en `SENSOR_TARGET`, `SENSOR_OUTPUT` (lampstand %), na kalibratie 6× `SENSOR_CAL\|<kanaal>\|...`, `SENSOR_DEBUG_INFO` |
| `SENSOR_SET\|key=value` | `SENSOR_SETTINGS` |
| `I2C_CONFIG\|<10/50/100/400>` | `OK\|I2C_CONFIG\|<khz>` |
| `VERSION` *(nieuw)* | `VERSION\|biolights-fw\|<versie>\|rust-embassy` |
| `BOOTSEL` *(nieuw)* | `OK\|BOOTSEL`, daarna herstart als `RPI-RP2`-schijf |
| fout | `ERR\|<reden>` |

## Bouwen en flashen (Windows)

Eenmalig installeren:

```powershell
winget install --id Rustlang.Rustup
```
```powershell
rustup target add thumbv6m-none-eabi
```
```powershell
winget install --id BrechtSanders.WinLibs.POSIX.MSVCRT
```

(Met de GNU-host-toolchain van Rust. WinLibs levert `dlltool`/`as` die de
build-tools van embassy-rp op de pc nodig hebben; Python 3 is nodig voor
`tools/elf2uf2.py`.)

Daarna:

```powershell
.\build.ps1
```
```powershell
.\build.ps1 -Flash COM15
```
```powershell
.\build.ps1 -Publish
```

`-Publish` kopieert de build naar `../pwm_controller.uf2` en verhoogt
`CACHE_NAME` in `../sw.js`, zodat bezoekers met de offline-cache ook de nieuwe
versie krijgen. Na merge naar `main` staat hij op biolights.nl.

`-Flash` zet het bord zelf in de bootloader (met `BOOTSEL`, of een 1200-baud
touch voor de oude C++-firmware) en kopieert `dist/biolights-fw.uf2`. Werkt
dat niet (bijv. firmware crasht vóór USB): houd de BOOTSEL-knop ingedrukt
tijdens het aansluiten en sleep de `.uf2` naar de `RPI-RP2`-schijf.

Een nieuwe, lege RP2040 start vanzelf als `RPI-RP2`-schijf: daar volstaat het
kopiëren van de `.uf2`.

## Structuur

- `core/` — `biolights-core`: protocol, schema-interpolatie, config-formaat,
  sensorinstellingen. Hardware-onafhankelijk, getest op de pc
  (`cargo test -p biolights-core --target x86_64-pc-windows-gnu`).
- `src/main.rs` — taken: licht (PWM + `DUTY`), USB rx/tx, sensor, watchdog.
- `src/as7341.rs` — async AS7341-driver (registers volgens Adafruit_AS7341).
- `src/storage.rs` — config in flash.
- `tools/elf2uf2.py` — ELF → UF2, zonder afhankelijkheden.
- `tools/serial.ps1` — regels sturen/lezen vanaf de command line.

## Bekende beperkingen / open punten

- **Klok zonder RTC**: na stroomuitval hervat de klok vanaf het laatst
  opgeslagen kwartier; het schema verschuift dus met de duur van de
  onderbreking (plus maximaal 15 min) tot de webapp opnieuw synchroniseert.
- **Flicker**-band rapporteert 0 (flicker-detectie nog niet geïmplementeerd).
- AS7341-driver is nog niet op een echte sensor getest (testbord had er geen).
- VID:PID `2E8A:000A` is die van de Pico SDK; voor een product kun je bij
  Raspberry Pi gratis een eigen PID aanvragen.
