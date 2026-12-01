// Daglichtcompensatie: JavaScript-tegenhanger van firmware/core/src/control.rs,
// zodat de Mock-sensor zich precies zo gedraagt als de echte controller.
// Houd beide gelijk als je het algoritme aanpast.
//
// De setpoints zijn de wenswaarde: hoeveel licht de plant per kanaal moet
// krijgen (in % van dat lampkanaal op vol vermogen), daglicht inbegrepen.
// Met een kalibratiematrix M (band x kanaal, sensorrespons per 1% duty) geldt:
//   gemeten = M * lampduty + daglicht
// en zoekt solve() de lampduty (0 <= duty <= wenswaarde) waarbij
// lamp + daglicht zo goed mogelijk gelijk is aan M * wenswaarde.

const DC_BANDS = 10;    // F1..F8, Clear, NIR (Flicker doet niet mee)
const DC_CHANNELS = 6;
const DC_MAX_STEP_PER_S = 10;
const DC_MIN_RELATIVE_RESPONSE = 0.02;

function dcLamp(m, duty) {
    const out = new Array(DC_BANDS).fill(0);
    for (let b = 0; b < DC_BANDS; b++) {
        for (let c = 0; c < DC_CHANNELS; c++) out[b] += m[b][c] * duty[c];
    }
    return out;
}

function dcMeasurable(m) {
    const norms = [];
    for (let c = 0; c < DC_CHANNELS; c++) {
        let n = 0;
        for (let b = 0; b < DC_BANDS; b++) n += m[b][c] * m[b][c];
        norms.push(n);
    }
    const max = Math.max(...norms);
    const limit = max * DC_MIN_RELATIVE_RESPONSE * DC_MIN_RELATIVE_RESPONSE;
    return norms.map(n => max > 0 && n > limit);
}

function dcAmbient(m, measured, duty) {
    const lamp = dcLamp(m, duty);
    return measured.slice(0, DC_BANDS).map((v, b) => Math.max(0, v - lamp[b]));
}

function dcSmooth(prev, next, alpha) {
    if (!prev) return next.slice();
    return prev.map((p, b) => p + alpha * (next[b] - p));
}

function dcSolve(m, target, ambient) {
    const measurable = dcMeasurable(m);
    const wanted = dcLamp(m, target);
    const y = wanted.map((w, b) => w - ambient[b]);
    const d = target.slice();
    for (let iter = 0; iter < 60; iter++) {
        for (let c = 0; c < DC_CHANNELS; c++) {
            if (!measurable[c]) { d[c] = target[c]; continue; }
            const lamp = dcLamp(m, d);
            let grad = 0, norm2 = 0;
            for (let b = 0; b < DC_BANDS; b++) {
                grad += m[b][c] * (lamp[b] - y[b]);
                norm2 += m[b][c] * m[b][c];
            }
            d[c] = Math.min(target[c], Math.max(0, d[c] - grad / norm2));
        }
    }
    return d;
}

function dcRamp(current, goal, maxStep) {
    return current.map((v, c) => v + Math.max(-maxStep, Math.min(maxStep, goal[c] - v)));
}

if (typeof module !== 'undefined' && module.exports) {
    module.exports = { DC_BANDS, DC_CHANNELS, DC_MAX_STEP_PER_S, dcLamp, dcMeasurable, dcAmbient, dcSmooth, dcSolve, dcRamp };
}
