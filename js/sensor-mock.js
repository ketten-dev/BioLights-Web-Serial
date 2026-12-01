// Mock-sensor: simuleert de controller met AS7341, inclusief daglicht, wolken en
// de daglichtcompensatie van de firmware (js/daylight-control.js), zodat de
// spectrumgrafiek zonder hardware hetzelfde gedrag laat zien.
//
// Verwacht als globals (via eerdere <script>-tags; in Node zet de testsetup ze op
// `global`): interpolateFrame/interpolateValue, de format*/parse*-functies uit
// sensor-protocol.js en de dc*-functies uit daylight-control.js.
//
// Twee soorten scenario's:
// - met `model` (standaard): fysisch model, gemeten = daglicht x wolken + lamp
// - met alleen `timeline` (oude scenario-bestanden): vaste bandwaarden per tijdstip

const MOCK_WL_MIN = 350, MOCK_WL_MAX = 1000, MOCK_WL_STEP = 2;

// Emissiespectra van de 6 lampkanalen (piek nm, FWHM nm, relatief vermogen).
// Witte LED = blauwe pomp + breed fosforspectrum.
const MOCK_LEDS = [
    [{ nm: 390, fwhm: 15, w: 0.6 }],                          // UV
    [{ nm: 450, fwhm: 20, w: 1.0 }],                          // Deep Blue
    [{ nm: 470, fwhm: 25, w: 1.0 }],                          // Blue
    [{ nm: 450, fwhm: 20, w: 0.35 }, { nm: 570, fwhm: 120, w: 1.0 }], // White
    [{ nm: 660, fwhm: 20, w: 1.0 }],                          // Hyper Red
    [{ nm: 730, fwhm: 30, w: 0.8 }]                           // IR (far-red)
];

function mockGauss(x, mu, fwhm) {
    const sigma = fwhm / (2 * Math.sqrt(2 * Math.log(2)));
    return Math.exp(-((x - mu) ** 2) / (2 * sigma * sigma));
}

// Gevoeligheid van een sensorband op golflengte wl. Clear = breed en vlak.
function mockBandResponse(band, wl) {
    if (band.label === 'Clear') return 0.15;
    if (!Number.isFinite(band.wavelength_nm) || !Number.isFinite(band.fwhm_nm)) return 0;
    return mockGauss(wl, band.wavelength_nm, band.fwhm_nm);
}

// Sensorrespons (per band) op een spectrum f(wl).
function mockProject(bands, f) {
    return bands.slice(0, DC_BANDS).map(band => {
        let sum = 0;
        for (let wl = MOCK_WL_MIN; wl <= MOCK_WL_MAX; wl += MOCK_WL_STEP) sum += mockBandResponse(band, wl) * f(wl);
        return sum * MOCK_WL_STEP;
    });
}

// Kalibratiematrix M[band][kanaal] per 1% duty, met één gemeenschappelijke
// schaal: UV/IR vallen daardoor (net als bij de echte sensor) grotendeels
// buiten de banden en tellen als "niet meetbaar".
function mockCalibration(bands) {
    const cols = MOCK_LEDS.map(parts => mockProject(bands, wl =>
        parts.reduce((s, p) => s + p.w * mockGauss(wl, p.nm, p.fwhm), 0)));
    const scale = Math.max(...cols[4]); // Hyper Red op 100% = 1.0 in zijn sterkste band
    const m = [];
    for (let b = 0; b < DC_BANDS; b++) m.push(cols.map(col => col[b] / scale / 100));
    return m;
}

// Daglicht (zonnespectrum ~5800 K) op volle sterkte, in dezelfde eenheden.
function mockDaylightShape(bands, peak) {
    const planck = wl => {
        const l = wl * 1e-9;
        return 1 / (l ** 5 * (Math.exp(1.4388e-2 / (l * 5800)) - 1));
    };
    const ref = planck(500);
    const raw = mockProject(bands, wl => planck(wl) / ref);
    const max = Math.max(...raw.slice(0, 8));
    return raw.map(v => v / max * peak);
}

// Zonnestand 0..1 over de dag.
function mockSun(model, minutes) {
    const { sunrise, sunset } = model;
    if (minutes <= sunrise || minutes >= sunset) return 0;
    return Math.pow(Math.sin(Math.PI * (minutes - sunrise) / (sunset - sunrise)), 1.3);
}

// Wolken die over de "echte" klok voorbij trekken: 1 = helder, ~0.25 = dik bewolkt.
function mockCloudFactor(model, epochSeconds) {
    const s = epochSeconds;
    const n = 0.5
        + 0.25 * Math.sin(2 * Math.PI * s / 47)
        + 0.15 * Math.sin(2 * Math.PI * s / 113 + 1.3)
        + 0.10 * Math.sin(2 * Math.PI * s / 271 + 2.1);
    const lo = 1 - model.cloudiness - 0.15, hi = 1 - model.cloudiness + 0.15;
    const t = Math.max(0, Math.min(1, (n - lo) / (hi - lo)));
    const cover = t * t * (3 - 2 * t);
    return 1 - 0.75 * cover;
}

function mockSetting(scenario, key, fallback) {
    const s = scenario.settings.find(x => x.key === key);
    return s ? s.value : fallback;
}

// Oude scenario's: bandwaarden direct uit een tijdlijn.
function getMockBandValues(scenario, nowMinutes) {
    const sorted = scenario.timeline
        .map((point, idx) => ({ time: point.time_mins, values: point.values, originalIndex: idx }))
        .sort((a, b) => a.time - b.time);
    const frame = interpolateFrame(sorted, nowMinutes);
    return scenario.bands.map((band, i) => {
        const raw = interpolateValue(frame, nowMinutes, i);
        return Math.max(0, Math.min(1, raw));
    });
}

// Eén meetronde van het fysische model; houdt de regeltoestand bij in scenario._state.
function mockMeasure(scenario, nowMinutes, targetDuty, nowMs) {
    const model = scenario.model;
    if (!scenario._state) {
        scenario._state = {
            m: mockCalibration(scenario.bands),
            daylightShape: mockDaylightShape(scenario.bands, model.peak),
            output: targetDuty.slice(),
            daylightEst: null,
            lastMs: nowMs
        };
    }
    const st = scenario._state;
    const dt = Math.max(0, Math.min(10, (nowMs - st.lastMs) / 1000));
    st.lastMs = nowMs;

    const sun = mockSun(model, nowMinutes);
    const clouds = mockCloudFactor(model, nowMs / 1000);
    const daylight = st.daylightShape.map(v => v * sun * clouds);
    const lamp = dcLamp(st.m, st.output);
    const noise = () => 1 + (Math.random() - 0.5) * 0.02;
    const measured = daylight.map((v, b) => (v + lamp[b]) * noise());

    // Zelfde stappen als de firmware: daglicht schatten, doel bepalen, geleidelijk bijsturen
    st.daylightEst = dcSmooth(st.daylightEst, dcAmbient(st.m, measured, st.output), 0.5);
    const compensate = mockSetting(scenario, 'daylight_compensation', 1) === 1;
    const goal = compensate ? dcSolve(st.m, targetDuty, st.daylightEst) : targetDuty.slice();
    st.output = dcRamp(st.output, goal, DC_MAX_STEP_PER_S * Math.max(dt, 1));

    return {
        measured,
        lamp: dcLamp(st.m, st.output),
        target: dcLamp(st.m, targetDuty),
        debug: [
            { key: 'mode', value: compensate ? 'daylight' : 'schedule' },
            { key: 'sun', value: `${Math.round(sun * 100)}%` },
            { key: 'clouds', value: `${Math.round((1 - clouds) / 0.75 * 100)}% cover` },
            { key: 'output', value: st.output.map(v => v.toFixed(1)).join('/') }
        ]
    };
}

// targetDuty: wenswaarde per kanaal (uit de setpoints) op dit moment.
function mockHandleCommand(scenario, line, nowMinutes, targetDuty = [0, 0, 0, 0, 0, 0]) {
    const pad = values => values.concat(new Array(Math.max(0, scenario.bands.length - values.length)).fill(0));

    if (line === SENSOR_READ_LINE) {
        if (!scenario.model) {
            return [
                formatSensorInfoLine(scenario.sensor_name, scenario.bands),
                formatSensorSettingsLine(scenario.settings),
                formatSensorDataLine(getMockBandValues(scenario, nowMinutes))
            ];
        }
        const r = mockMeasure(scenario, nowMinutes, targetDuty, Date.now());
        return [
            formatSensorInfoLine(scenario.sensor_name, scenario.bands),
            formatSensorSettingsLine(scenario.settings),
            formatSensorDataLine(pad(r.measured)),
            formatBandLine('SENSOR_LAMP', pad(r.lamp)),
            formatBandLine('SENSOR_TARGET', pad(r.target)),
            formatSensorDebugInfoLine(r.debug)
        ];
    }

    if (line === 'CALIBRATE' && scenario.model) {
        const m = mockCalibration(scenario.bands);
        const out = ['CAL|START'];
        for (let c = 0; c < DC_CHANNELS; c++) {
            const response = m.reduce((s, row) => s + row[c], 0);
            out.push(`CAL|CH|${c + 1}|${response.toFixed(6)}`);
        }
        out.push(`CAL|OK|measurable,${dcMeasurable(m).map(x => (x ? 1 : 0)).join(',')}`);
        return out;
    }

    const setCmd = parseSensorSetLine(line);
    if (setCmd) {
        const setting = scenario.settings.find(s => s.key === setCmd.key);
        if (setting) {
            if (setting.type === 'number') {
                setting.value = Math.max(setting.min, Math.min(setting.max, setCmd.value));
            } else if (setting.type === 'enum' && setting.options.includes(setCmd.value)) {
                setting.value = setCmd.value;
            }
        }
        return [formatSensorSettingsLine(scenario.settings)];
    }

    return [];
}

if (typeof module !== 'undefined' && module.exports) {
    module.exports = { getMockBandValues, mockHandleCommand, mockCalibration, mockDaylightShape, mockSun, mockCloudFactor };
}
