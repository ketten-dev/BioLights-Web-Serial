// Mock-sensor: simuleert de controller met AS7341, inclusief daglicht, wolken en
// de daglichtcompensatie van de firmware (js/daylight-control.js), zodat de
// spectrumgrafiek zonder hardware hetzelfde gedrag laat zien.
//
// Verwacht als globals (via eerdere <script>-tags; in Node zet de testsetup ze op
// `global`): interpolateFrame/interpolateValue, de format*/parse*-functies uit
// sensor-protocol.js, de dc*-functies uit daylight-control.js en de spec*-functies
// uit spectrum-model.js.
//
// Twee soorten scenario's:
// - met `model` (standaard): fysisch model, gemeten = daglicht x wolken + lamp
// - met alleen `timeline` (oude scenario-bestanden): vaste bandwaarden per tijdstip

// Spectra van de lampkanalen, sensorbanden en daglicht komen uit
// js/spectrum-model.js, zodat de Mock en de spectrumgrafiek hetzelfde model delen.
// De gesimuleerde lamp heeft de standaardkanalen (UV, Deep Blue, Blue, White,
// Hyper Red, IR), ongeacht hoe de gebruiker de kanalen noemt - net als echte hardware.
function mockLedResponses(bands) {
    return SPEC_DEFAULT_LABELS.map((label, c) =>
        specProject(bands, specLedSpectrum(specLedParts(label, c)), DC_BANDS));
}

// Sensortelling per modeleenheid: Hyper Red op 100% = 1.0 in zijn sterkste band.
function mockSensorGain(bands) {
    return 1 / (100 * Math.max(...mockLedResponses(bands)[4]));
}

// Kalibratiematrix M[band][kanaal] per 1% duty. UV/IR vallen (net als bij de
// echte sensor) grotendeels buiten de banden en tellen als "niet meetbaar".
function mockCalibration(bands) {
    const cols = mockLedResponses(bands);
    const g = mockSensorGain(bands);
    const m = [];
    for (let b = 0; b < DC_BANDS; b++) m.push(cols.map(col => col[b] * g));
    return m;
}

// Daglicht (zonnespectrum ~5800 K) op volle sterkte, in sensortellingen;
// `peak` = sterkste band t.o.v. Hyper Red op 100%.
function mockDaylightShape(bands, peak) {
    const raw = specProject(bands, specDaylightShape(), DC_BANDS);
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
        m: st.m,
        output: st.output.slice(),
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
            formatBandLine('SENSOR_OUTPUT', r.output),
            ...formatCalLines(r.m),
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
