// Battery profiles for the Battery monitor, written in Rhai (https://rhai.rs).
//
// Each profile("name", #{ ... }) defines a profile that a monitor chooses by
// name. Its fields:
//   unit         the unit of the values it fits, e.g. "mV" (optional; used to
//                suggest the profile)
//   description  shown in the list of profiles (optional)
//   empty, full  the value at 0 % and at 100 %. Without `percent`, the level
//                is a straight line between them.
//   percent      a function from the value to the level in %, for batteries
//                whose voltage doesn't fall evenly, e.g. |mv| curve(mv, [...])
//
// Helpers for `percent`:
//   curve(value, [[value, %], ...])  straight lines between the points, sorted
//                                    by value; the end values beyond the ends
//   linear(value, empty, full)       the straight line from empty to full
// Levels are kept within 0–100 %.
//
// A monitor picks a profile by name, so a change here changes every monitor
// using it. The daemon picks up changes to this file while it runs; mistakes
// are shown on the Battery monitor screen. Zigbee2MQTT reports `voltage` in
// millivolts, so use the (mV) profiles there.

profile("Percent", #{
    unit: "%",
    description: "The device reports the battery in %",
    empty: 0,
    full: 100,
});

// Lithium coin cells stay near 3 V for most of their life and drop quickly
// at the end, so a straight line would show them half empty far too early.
// These points are a starting point: adjust them to what your devices report.
const COIN_CELL = [[2500, 0], [2700, 10], [2800, 25], [2900, 60], [3000, 100]];

profile("CR2032 (mV)", #{
    unit: "mV",
    description: "Coin cell, e.g. Aqara and IKEA sensors",
    empty: 2500,
    full: 3000,
    percent: |mv| curve(mv, COIN_CELL),
});

profile("CR2450 (mV)", #{
    unit: "mV",
    description: "Larger coin cell",
    empty: 2500,
    full: 3000,
    percent: |mv| curve(mv, COIN_CELL),
});

// Alkaline cells fall fairly evenly.
profile("2×AA/AAA alkaline (mV)", #{
    unit: "mV",
    empty: 2000,
    full: 3000,
});

profile("2×AA/AAA alkaline (V)", #{
    unit: "V",
    empty: 2.0,
    full: 3.0,
});

profile("Li-ion 1 cell (V)", #{
    unit: "V",
    empty: 3.3,
    full: 4.2,
    percent: |v| curve(v, [[3.3, 0], [3.6, 10], [3.7, 40], [3.8, 60], [3.9, 75], [4.0, 85], [4.2, 100]]),
});
