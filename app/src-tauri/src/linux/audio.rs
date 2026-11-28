//! The processes playing sound now. PipeWire (`pw-dump`): a playback stream whose node is `running`
//! and not muted. A stream held open in silence goes `idle` there, as the Steam Deck's
//! speech-dispatcher stream always is, so it never counts. Without PipeWire, PulseAudio (`pactl`):
//! a stream neither paused (corked) nor muted. Both are command-line tools, so the app carries no
//! audio library of its own.
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};

static WARNED: AtomicBool = AtomicBool::new(false);

fn json(program: &str, args: &[&str]) -> Option<Value> {
    let out = std::process::Command::new(program).args(args).output().ok()?;
    serde_json::from_slice(&out.stdout).ok()
}

pub fn sounding() -> Vec<u32> {
    if let Some(objects) = json("pw-dump", &[]) {
        return pipewire(&objects);
    }
    if let Some(streams) = json("pactl", &["-f", "json", "list", "sink-inputs"]) {
        return pulse(&streams);
    }
    if !WARNED.swap(true, Ordering::Relaxed) {
        eprintln!("audio: neither pw-dump nor pactl answered");
    }
    Vec::new()
}

fn pid(value: Option<&Value>) -> Option<u32> {
    let v = value?;
    v.as_u64().map(|p| p as u32).or_else(|| v.as_str()?.parse().ok()).filter(|p| *p > 0)
}

fn push(pids: &mut Vec<u32>, pid: Option<u32>) {
    if let Some(p) = pid.filter(|p| !pids.contains(p)) {
        pids.push(p);
    }
}

fn pipewire(objects: &Value) -> Vec<u32> {
    let mut pids = Vec::new();
    for o in objects.as_array().into_iter().flatten() {
        let Some(info) = o.get("info") else { continue };
        let props = info.get("props");
        let playback = props.and_then(|p| p.get("media.class")).and_then(Value::as_str).is_some_and(|c| c.starts_with("Stream/Output/Audio"));
        let running = info.get("state").and_then(Value::as_str) == Some("running");
        let muted = info.pointer("/params/Props").and_then(Value::as_array).into_iter().flatten().any(|p| p.get("mute").and_then(Value::as_bool) == Some(true));
        if playback && running && !muted {
            push(&mut pids, pid(props.and_then(|p| p.get("application.process.id"))));
        }
    }
    pids
}

fn pulse(streams: &Value) -> Vec<u32> {
    let mut pids = Vec::new();
    for s in streams.as_array().into_iter().flatten() {
        if s.get("corked").and_then(Value::as_bool) == Some(true) || s.get("mute").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        push(&mut pids, pid(s.pointer("/properties/application.process.id")));
    }
    pids
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn only_running_unmuted_pipewire_streams_play() {
        let stream = |id: &str, state: &str, mute: bool| json!({ "info": { "state": state, "props": { "media.class": "Stream/Output/Audio", "application.process.id": id }, "params": { "Props": [{ "mute": mute }] } } });
        let objects = json!([
            stream("24042", "running", false),
            stream("1548", "idle", false),
            stream("12", "running", true),
            { "info": { "state": "running", "props": { "media.class": "Audio/Sink" } } },
            stream("24042", "running", false),
        ]);
        assert_eq!(super::pipewire(&objects), vec![24042]);
    }

    #[test]
    fn paused_and_muted_pulse_streams_are_silent() {
        let streams = json!([
            { "corked": false, "mute": false, "properties": { "application.process.id": "24042" } },
            { "corked": true, "mute": false, "properties": { "application.process.id": "11" } },
            { "corked": false, "mute": true, "properties": { "application.process.id": "12" } },
        ]);
        assert_eq!(super::pulse(&streams), vec![24042]);
    }
}
