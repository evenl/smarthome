// Mappers turn "set key of this device to value" into MQTT messages. The
// automations' device(...) and command(...), and setting values by hand in
// My devices, go through them. See the README, "Mappers".
//
// The daemon wrote this file when it created the mapper folder. Without it,
// Zigbee2MQTT devices can't be controlled: keep it, or a mapper of your own
// for them.
//
// A mapper has one of:
//   command: |d, key, value|   called for each value to set
//   set:     |d, values|       called once with all values set together,
//                              a map, e.g. #{ state: "ON", brightness: 200 }
// where
//   d      the device: d.id, d.name, d.protocol, d.model, d.vendor,
//          d.prefix (the topic its messages are under, e.g.
//          "zigbee2mqtt/hall_lamp"), d.topics and d.values (its values now)
//   key    the value to set, e.g. "state" or "brightness"
//   value  what to set it to, e.g. "ON" or 200
// and gives publish(topic, payload), or a list of them. A map payload is
// sent as JSON. Throw a text to refuse: throw "brightness is 0-254";
//
// options lists keys that aren't values of the device but go with the
// others, such as transition: they are only taken together with a value,
// and My devices doesn't offer them. transition is in milliseconds in all
// the mappers written by the daemon.

// Zigbee2MQTT: {"<key>": value, ...} to <device topic>/set. Without keys,
// the values the catalog marks writable can be set. Zigbee2MQTT wants
// transition in seconds.
mapper("Zigbee2MQTT", #{
    protocol: "zigbee2mqtt",
    options:  ["transition"],
    set:      |d, values| {
        if values.contains("transition") { values.transition = values.transition / 1000.0; }
        publish(`${d.prefix}/set`, values)
    },
});
