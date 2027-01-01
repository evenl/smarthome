// Automations, written in Rhai (https://rhai.rs).
//
// Every .rhai file in this folder (scripts/automation) is read, so you can
// split your rules over several files, e.g. one per room. Rule names are
// shared by all files: rule_state("...") can use a rule of another file.
// A file with a mistake is reported on the Automations screen and keeps its
// last good version running; the other files are not affected.
//
// Each rule("name", #{ ... }) is a condition that is on or off. Its fields:
//   inputs       what the rule looks at, by name:
//                  value("kitchen/Freezer", "temperature")  a device value
//                  rule_state("Nobody home")                whether a rule is on
//                Devices are named "location_id/Name" as in My devices, or just
//                "Name" when only one device has that name (a device ID works
//                too).
//   when         a function from the inputs to true (on) or false (off),
//                e.g. |i| i.temp > -12
//   level        optional: the level of its notification: "error", "warn",
//                "info" (the default), "debug" or "trace"
//   notify       optional: raise a notification while the rule is on. true
//                (the rule's name), a text, or a function of the inputs
//                giving the text, e.g. |i| `Freezer is at ${i.temp} °C`
//   description  optional, shown on the Automations screen
//
// Timers (optional), given as seconds(n), minutes(n) or hours(n):
//   delay_on     the condition must hold this long before the rule turns on,
//                e.g. minutes(5) for "the door has been open 5 minutes"
//   delay_off    the rule stays on this long after the condition stops
//                holding, e.g. minutes(3) for "3 minutes after the last motion"
//   repeat       while on, raise the notification again this often (even if
//                it was dismissed), e.g. minutes(15); needs notify
//   reset        a function of the inputs; when it turns true, a running
//                delay starts over (or else the reminder), e.g.
//                |i| i.button == "single" to keep a light on longer
//
// Variables: declare them with variable("name", #{ initial: 0 }) (a number,
// true/false or a text; optional description). Rules read them as an input,
// variable("name"), and set them when they turn on or off:
//   set_when_on:  #{ opened: |v, i| v + 1 }   v is the variable's value now
//   set_when_off: #{ alarm: false }           or give the new value
// You can also set them on the Automations screen (Tab, then Enter). Their
// values are kept in variables.toml, so they survive a restart.
//
// A number can have a range and a step:
//   variable("level", #{ initial: 50, min: 0, max: 100, step: 10 });
// Values outside the range are refused (the rule shows the error); on the
// Automations screen the arrow keys change it by the step.
//
// Scope: a variable belongs to its file; other files can't see it, and may
// have their own variable of the same name. Add global: true to share it
// with all files:
//   variable("away", #{ initial: false, global: true });
//
// Enumerations: a type whose values are listed, e.g.
//   enumeration("Mode", ["home", "away", "night"]);
//   variable("mode", #{ type: "Mode", initial: "home" });
// A variable of it holds one of those texts (compare with i.mode == "away");
// other values are refused. On the Automations screen Enter lists the values.
// Like variables, an enumeration belongs to its file unless declared with
//   enumeration("Mode", [...], #{ global: true });
//
// Constants: const LIMIT = -12; at the top of a file works in its rules by
// name, and in its own fn functions as global::LIMIT. Constants and fn
// functions belong to their file.
//
// Triggers: where a rule is on or off, a trigger fires at a moment, each time
// one of its inputs changes:
//   trigger("Button pressed", #{
//       inputs:  #{ b: value("hall/Button", "action") },
//       when:    |i, old| i.b == "single",       // optional filter
//       set:     #{ presses: |v, i| v + 1 },      // set variables
//       notify:  |i| `Button: ${i.b}`,            // a notification
//       restart: ["Hall light"],                  // restart rules' timers
//   });
// A device value fires it on every message that has it, even with the same
// value (a button pressed twice fires twice; a message clearing the value
// doesn't fire). A variable or rule_state input fires it when its value
// changes. on: ["b"] limits which inputs fire it (the others are only
// read); by default all do, except the variables it sets itself. Its
// functions may take the previous values as a second argument, e.g.
// |i, old| i.t - old.t > 2 (the last one for set: |v, i, old|). Each firing
// adds a notification; restart does what r does on the screen.
// It needs at least one of set, notify and restart.
//
// On the Automations screen, r restarts the selected rule's timer and c ends
// it at once. On the main menu, z snoozes an automation's notification for
// an hour.
//
// A rule is worked out again whenever one of its inputs changes. It waits
// (and stays as it was) until every input has a value. Its notification is
// raised when it turns on and marked as ended when it turns off (the main
// menu keeps notifications as a log until you dismiss them); a dismissed one
// comes back only after the rule has been off.
//
// The Automations screen draws each rule with its inputs and live values.
// The daemon picks up new, changed and removed files while it runs; mistakes
// are shown on that screen.
//
// Examples (remove the // to use them, and use your own device names):
//
// rule("Freezer warm", #{
//     inputs: #{ temp: value("kitchen/Freezer", "temperature") },
//     when:   |i| i.temp > -12,
//     notify: |i| `Freezer is at ${i.temp} °C`,
// });
//
// rule("Door left open", #{
//     inputs:   #{ door: value("hallway/Front door", "contact") },
//     when:     |i| !i.door,
//     delay_on: minutes(5),
//     notify:   "The front door has been open for 5 minutes",
//     repeat:   minutes(15),
// });
//
// enumeration("Mode", ["home", "away", "night"], #{ global: true });
// variable("mode", #{ type: "Mode", initial: "home", global: true });
// variable("away", #{ initial: false, description: "Set when leaving" });
// variable("opened", #{ initial: 0 });
//
// rule("Back door opened", #{
//     inputs:      #{ back: value("Back door", "contact") },
//     when:        |i| !i.back,
//     set_when_on: #{ opened: |v, i| v + 1 },
// });
//
// rule("Opened while away", #{
//     inputs: #{ away: variable("away"), n: variable("opened") },
//     when:   |i| i.away && i.n > 0,
//     notify: |i| `The back door was opened ${i.n} times while away`,
// });
//
// rule("Nobody home", #{
//     description: "No motion in the hallway and the front door shut",
//     inputs: #{ hall: value("hallway/Motion", "occupancy"),
//                door: value("hallway/Front door", "contact") },
//     when:   |i| !i.hall && i.door,
// });
//
// rule("Door opened while away", #{
//     inputs: #{ away: rule_state("Nobody home"),
//                back: value("Back door", "contact") },
//     when:   |i| i.away && !i.back,
//     notify: "The back door opened while nobody is home",
// });
//
// trigger("Hall button", #{
//     inputs:  #{ b: value("hallway/Button", "action") },
//     when:    |i, old| i.b == "single",
//     restart: ["Nobody home"],
// });
//
// Controlling devices (see docs/automations.md, "Controlling devices"):
//
// rule("Hall light", #{
//     inputs:    #{ m: value("hallway/Motion", "occupancy") },
//     when:      |i| i.m,
//     delay_off: minutes(2),
//     control:   [ device("hallway/Lamp", "state", "ON", "OFF") ],
// });
//
// trigger("Fan button", #{
//     inputs: #{ b: value("kitchen/Button", "action") },
//     when:   |i, old| i.b == "single",
//     send:   [ command("kitchen/Fan", "state", "TOGGLE") ],
// });
//
// Time of day: clock() (see docs/automations.md, "Time of day"; sunrise and sunset need
// [home] in smarthome.toml):
//
// rule("Outside light", #{
//     inputs: #{ t: clock() },
//     when:   |i| i.t.minutes >= i.t.sunset - 30 && i.t.hour < 23,
// });
//
// A card, on the Dashboard (see docs/automations.md, "Cards"):
//
// variable("guests", #{ initial: false });
//
// card("living", #{
//     title: "Living room",
//     widgets: [
//         toggle("Guests", variable("guests")),
//         button("Movie", "movie"),
//         display("Temperature", value("living_room/Sensor", "temperature")),
//     ],
// });
//
// trigger("Movie time", #{
//     inputs: #{ b: button("movie") },
//     send:   [ command("living_room/Lamp", "brightness", 20) ],
// });
