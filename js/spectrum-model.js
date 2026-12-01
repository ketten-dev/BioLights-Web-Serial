// Spectraal model van de lampkanalen en het daglicht, voor de spectrumgrafiek.
//
// Elk kanaal krijgt een emissiespectrum op basis van zijn label ("Deep Blue",
// "White", "660", ...). Daarmee is het gewenste spectrum (de setpoints) altijd
// te tekenen, ook zonder sensor. Met een gekalibreerde sensor worden de gemeten
// bandwaarden in dezelfde eenheid omgerekend:
//   - de kalibratiematrix M (sensortelling per 1% duty, per band en kanaal)
//     geeft per kanaal hoe sterk die lamp echt is t.o.v. het model;
//   - daglicht = gemeten - lamp, gefit met een zonnespectrum (~5800 K).
//
// Eenheid: relatief spectraal vermogen per nm. Een kanaal op 100% heeft een
// oppervlak van 100 x zijn relatieve rendement; daglicht met a = 1 geeft
// evenveel licht in 400-700 nm als een kanaal op 100%.
//
// Gedeeld door index.html en js/sensor-mock.js (de Mock gebruikt dezelfde
// spectra, zodat de simulatie en de grafiek met elkaar kloppen).

const SPEC_WL_MIN = 350, SPEC_WL_MAX = 1000, SPEC_WL_STEP = 2;
const SPEC_CHANNELS = 6;
const SPEC_DEFAULT_LABELS = ['UV', 'Deep Blue', 'Blue', 'White', 'Hyper Red', 'IR'];

// Trefwoorden (NL/EN) -> emissie (piek nm, FWHM nm, gewicht). Volgorde = prioriteit:
// specifieke namen ("deep blue", "far red") vóór de algemene ("blue", "red").
// Witte LED = blauwe pomp + breed fosforspectrum.
const SPEC_LED_TYPES = [
    { keywords: ['deep blue', 'royal blue', 'diepblauw'], parts: [{ nm: 450, fwhm: 20, w: 1 }] },
    { keywords: ['hyper red', 'deep red', 'dieprood'], parts: [{ nm: 660, fwhm: 20, w: 1 }] },
    { keywords: ['far red', 'far-red', 'farred', 'verrood', 'ir', 'infrarood', 'infrared'], parts: [{ nm: 730, fwhm: 30, w: 0.8 }] },
    { keywords: ['uv', 'ultraviolet', 'violet'], parts: [{ nm: 390, fwhm: 15, w: 0.6 }] },
    { keywords: ['warm white', 'warm wit', 'warmwit'], parts: [{ nm: 450, fwhm: 20, w: 0.12 }, { nm: 610, fwhm: 130, w: 0.88 }] },
    { keywords: ['cool white', 'koud wit', 'koudwit'], parts: [{ nm: 450, fwhm: 20, w: 0.3 }, { nm: 550, fwhm: 110, w: 0.7 }] },
    { keywords: ['wit', 'white', 'full spectrum', 'full-spectrum'], parts: [{ nm: 450, fwhm: 20, w: 0.2 }, { nm: 580, fwhm: 120, w: 0.8 }] },
    { keywords: ['cyaan', 'cyan'], parts: [{ nm: 500, fwhm: 30, w: 1 }] },
    { keywords: ['blauw', 'blue'], parts: [{ nm: 470, fwhm: 25, w: 1 }] },
    { keywords: ['groen', 'green'], parts: [{ nm: 525, fwhm: 35, w: 1 }] },
    { keywords: ['amber', 'geel', 'yellow'], parts: [{ nm: 590, fwhm: 20, w: 1 }] },
    { keywords: ['oranje', 'orange'], parts: [{ nm: 610, fwhm: 20, w: 1 }] },
    { keywords: ['rood', 'red'], parts: [{ nm: 630, fwhm: 20, w: 1 }] }
];

function specGrid() {
    const wl = [];
    for (let x = SPEC_WL_MIN; x <= SPEC_WL_MAX; x += SPEC_WL_STEP) wl.push(x);
    return wl;
}

function specGauss(x, mu, fwhm) {
    const sigma = fwhm / (2 * Math.sqrt(2 * Math.log(2)));
    return Math.exp(-((x - mu) ** 2) / (2 * sigma * sigma));
}

// Emissie-onderdelen voor een kanaallabel. Een getal ("680") = LED met die piek.
// Onbekend of leeg: het standaardlabel van dat kanaal.
function specLedParts(label, index) {
    const clean = (label || '').toLowerCase().trim();
    const nm = Number(clean);
    if (clean !== '' && Number.isFinite(nm) && nm > 0) return [{ nm, fwhm: 25, w: 1 }];
    const match = SPEC_LED_TYPES.find(t => t.keywords.some(k => clean.includes(k)));
    if (match) return match.parts;
    const fallback = SPEC_DEFAULT_LABELS[index % SPEC_CHANNELS].toLowerCase();
    return SPEC_LED_TYPES.find(t => t.keywords.some(k => fallback.includes(k))).parts;
}

// Spectrum van één kanaal per 1% duty op het raster: oppervlak = som van de gewichten.
function specLedSpectrum(parts, wl = specGrid()) {
    const out = wl.map(() => 0);
    for (const p of parts) {
        const sigma = p.fwhm / (2 * Math.sqrt(2 * Math.log(2)));
        const norm = p.w / (sigma * Math.sqrt(2 * Math.PI));
        wl.forEach((x, i) => { out[i] += norm * specGauss(x, p.nm, p.fwhm); });
    }
    return out;
}

// Zonnespectrum (~5800 K), geschaald tot oppervlak 100 binnen 400-700 nm.
function specDaylightShape(wl = specGrid()) {
    const planck = x => {
        const l = x * 1e-9;
        return 1 / (l ** 5 * (Math.exp(1.4388e-2 / (l * 5800)) - 1));
    };
    const raw = wl.map(planck);
    let par = 0;
    wl.forEach((x, i) => { if (x >= 400 && x <= 700) par += raw[i] * SPEC_WL_STEP; });
    return raw.map(v => v / par * 100);
}

// Gevoeligheid van een sensorband op golflengte x. Clear = breed en vlak.
function specBandResponse(band, x) {
    if (band.label === 'Clear') return 0.15;
    if (!Number.isFinite(band.wavelength_nm) || !Number.isFinite(band.fwhm_nm)) return 0;
    return specGauss(x, band.wavelength_nm, band.fwhm_nm);
}

// Sensorrespons per band (eerste `count` banden) op een spectrum op het raster.
function specProject(bands, spectrum, count = bands.length, wl = specGrid()) {
    return bands.slice(0, count).map(band => {
        let sum = 0;
        wl.forEach((x, i) => { sum += specBandResponse(band, x) * spectrum[i]; });
        return sum * SPEC_WL_STEP;
    });
}

// Banden met een eigen golflengte (F1-F8, NIR) die ook in de kalibratie zitten.
function specFitBands(bands, calRows) {
    return bands
        .map((b, i) => (i < calRows && b.label !== 'Clear'
            && Number.isFinite(b.wavelength_nm) && Number.isFinite(b.fwhm_nm) ? i : -1))
        .filter(i => i >= 0);
}

function specSum(spectra, coeffs) {
    const out = spectra[0].map(() => 0);
    spectra.forEach((s, c) => {
        const k = coeffs[c];
        if (k) s.forEach((v, i) => { out[i] += k * v; });
    });
    return out;
}

// Rekent alle curves voor de grafiek uit.
//   labels   - 6 kanaallabels
//   target   - 6 wenswaarden (0-100) op het tijdstip van de tijdlijn
//   output   - 6 werkelijke lampwaarden (na compensatie), of null
//   cal      - kalibratiematrix M[band][kanaal] (per 1% duty), of null
//   bands    - banden uit SENSOR_INFO, of null
//   measured - gemeten bandwaarden (basic counts), of null
// Geeft { wl, desired, compensated, daylight, measured, daylightLevel, lampScale }
// terug; curves zonder gegevens zijn null.
function specCompute({ labels, target, output = null, cal = null, bands = null, measured = null }) {
    const wl = specGrid();
    const leds = Array.from({ length: SPEC_CHANNELS }, (_, c) => specLedSpectrum(specLedParts(labels[c], c), wl));

    // Lampsterkte per kanaal t.o.v. het model, uit de kalibratie (alleen meetbare kanalen)
    let lampScale = new Array(SPEC_CHANNELS).fill(1);
    let gain = null; // sensortelling per modeleenheid
    let fitIdx = [];
    if (cal && bands) {
        fitIdx = specFitBands(bands, cal.length);
        const model = leds.map(s => specProject(bands, s, cal.length, wl));
        const measurable = typeof dcMeasurable === 'function' ? dcMeasurable(cal) : new Array(SPEC_CHANNELS).fill(true);
        const k = leds.map((_, c) => {
            let num = 0, den = 0;
            for (const b of fitIdx) { num += cal[b][c] * model[c][b]; den += model[c][b] ** 2; }
            return den > 0 ? num / den : 0;
        });
        const good = k.filter((v, c) => measurable[c] && v > 0).sort((a, b) => a - b);
        if (good.length) {
            gain = good[Math.floor(good.length / 2)];
            lampScale = k.map((v, c) => (measurable[c] && v > 0 ? v / gain : 1));
        }
    }

    const scaled = (duty) => duty.map((d, c) => Math.max(0, d) * lampScale[c]);
    const desired = specSum(leds, scaled(target));
    const compensated = output ? specSum(leds, scaled(output)) : null;

    let daylight = null, measuredCurve = null, daylightLevel = null;
    if (gain && output && measured && fitIdx.length) {
        const sun = specDaylightShape(wl);
        const sunCounts = specProject(bands, sun, cal.length, wl);
        let num = 0, den = 0;
        for (const b of fitIdx) {
            const lamp = cal[b].reduce((s, m, c) => s + m * output[c], 0);
            const d = (measured[b] ?? 0) - lamp;
            num += d * sunCounts[b];
            den += sunCounts[b] ** 2;
        }
        daylightLevel = den > 0 ? Math.max(0, num / (gain * den)) : 0;
        daylight = sun.map(v => v * daylightLevel);
        measuredCurve = compensated.map((v, i) => v + daylight[i]);
    }

    return { wl, desired, compensated, daylight, measured: measuredCurve, daylightLevel, lampScale };
}

if (typeof module !== 'undefined' && module.exports) {
    module.exports = {
        SPEC_WL_MIN, SPEC_WL_MAX, SPEC_WL_STEP, SPEC_CHANNELS, SPEC_DEFAULT_LABELS,
        specGrid, specLedParts, specLedSpectrum, specDaylightShape, specBandResponse,
        specProject, specCompute
    };
}
