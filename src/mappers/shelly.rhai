// Shelly devices (see zigbee2mqtt.rhai for how mappers work). The first
// mapper whose protocol and models fit a device is used; in models, *
// stands for any text.

// "on"/"off" for what a rule or My devices sends: true/false, or "on"/"off"
// as Gen1 devices report it.
fn on_off(value) {
    if value == true || value == "on" || value == "ON" { "on" } else { "off" }
}

// Gen1 relays (shellies/<model>-<id>/relay/<n>/command, "on" or "off").
// The catalog marks relay/0 (and relay/1 of the 2.5) writable.
mapper("Shelly Gen1 relay", #{
    protocol: "shelly",
    models:   ["shelly1", "shelly1pm", "shellyswitch25", "shellyplug*"],
    command:  |d, key, value| {
        if !key.starts_with("relay/") { throw `${key} can't be set (only relay/<n>)`; }
        publish(`${d.prefix}/${key}/command`, on_off(value))
    },
});

// Gen1 dimmers: light/0 switches it, brightness (0-100) sets the level,
// transition (ms) is how long the change takes. light/0 alone goes to
// light/0/command; anything else as one message to light/0/set.
mapper("Shelly Gen1 dimmer", #{
    protocol: "shelly",
    models:   ["shellydimmer", "shellydimmer2"],
    options:  ["transition"],
    set:      |d, values| {
        for key in values.keys() {
            if !["light/0", "brightness", "transition"].contains(key) {
                throw `${key} can't be set (only light/0, brightness and transition)`;
            }
        }
        if values.len() == 1 && values.contains("light/0") {
            return publish(`${d.prefix}/light/0/command`, on_off(values["light/0"]));
        }
        let payload = #{};
        if values.contains("light/0") { payload.turn = on_off(values["light/0"]); }
        if values.contains("brightness") { payload.brightness = values.brightness; }
        if values.contains("transition") { payload.transition = values.transition; }
        publish(`${d.prefix}/light/0/set`, payload)
    },
});

// Gen2 and later (Plus, Pro, Gen3, ...): an RPC call to <prefix>/rpc per
// component. "light:0.output" and "light:0.brightness" go in one Light.Set
// with id 0 (on, brightness); transition (ms) becomes its
// transition_duration (s). "switch:0.output" calls Switch.Set. Of these
// keys, My devices offers those a device has (or its catalog entry lists).
mapper("Shelly Gen2+", #{
    protocol: "shelly",
    models:   ["shellyplus*", "shellypro*", "*g3", "*g4"],
    keys:     ["switch:0.output", "switch:1.output", "switch:2.output", "switch:3.output",
               "light:0.output", "light:0.brightness", "light:1.output", "light:1.brightness"],
    options:  ["transition"],
    set:      |d, values| {
        let calls = #{};
        for key in values.keys() {
            if key == "transition" { continue; }
            let value = values[key];
            let parts = key.split(".");
            let component = parts[0].split(":");
            if parts.len() != 2 || component.len() != 2 { throw `${key} can't be set`; }
            let method = if component[0] == "light" { "Light.Set" }
                         else if component[0] == "switch" { "Switch.Set" }
                         else { throw `${key} can't be set (only light and switch)`; };
            let name = parts[0];
            if !calls.contains(name) {
                calls[name] = #{ method: method, params: #{ id: parse_int(component[1]) } };
            }
            if parts[1] == "output" {
                calls[name].params.on = value == true || value == "on" || value == "ON";
            } else if parts[1] == "brightness" && component[0] == "light" {
                calls[name].params.brightness = value;
            } else {
                throw `${key} can't be set`;
            }
        }
        let out = [];
        for name in calls.keys() {
            let rpc = calls[name];
            if values.contains("transition") {
                if rpc.method != "Light.Set" { throw `transition only works for lights, not ${name}`; }
                rpc.params.transition_duration = values.transition / 1000.0;
            }
            out.push(publish(`${d.prefix}/rpc`,
                             #{ id: 1, src: "smarthome", method: rpc.method, params: rpc.params }));
        }
        out
    },
});
