//! What the computer plays, from PipeWire.
//!
//! Outputs have a monitor there, which gives back what goes into them. Usually a desktop's session manager connects a
//! program that records, and it takes a microphone if there is no monitor or if the user once chose that. So we do not
//! let it, and make the connections ourselves: only with ports that are marked as a monitor.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use cleandesk_audio::{RATE, Sample};
use pipewire as pw;
use pw::link::Link;
use pw::metadata::{Metadata, MetadataListener};
use pw::properties::properties;
use pw::registry::GlobalObject;
use pw::spa;
use pw::spa::utils::dict::DictRef;
use pw::types::ObjectType;
use spa::param::ParamType;
use spa::param::audio::{AudioFormat, AudioInfoRaw};
use spa::pod::{Object, Pod, Value, serialize::PodSerializer};
use spa::utils::{Direction, SpaTypes};
use tracing::info;

use super::sound::Samples;

/// How long the computer can be without an output, for example while a headset connects.
const GIVE_UP_AFTER: Duration = Duration::from_secs(10);
/// The same at the start, when PipeWire only has to tell us about it.
const FIRST_OUTPUT: Duration = Duration::from_secs(2);

pub fn capture(samples: &Samples) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None).context("PipeWire does not run on this computer")?;
    let problem = Rc::new(RefCell::new(None));
    let _core_listener = core
        .add_listener_local()
        .error({
            let problem = problem.clone();
            move |id, _, _, message| {
                // Others are about single objects, such as a link to an output that is gone by now.
                if id == pw::core::PW_ID_CORE {
                    *problem.borrow_mut() = Some(format!("PipeWire has stopped: {message}"));
                }
            }
        })
        .register();

    let graph = Rc::new(RefCell::new(Graph::default()));
    let registry = core.get_registry_rc()?;
    let _registry_listener = registry
        .add_listener_local()
        .global({
            let (graph, registry) = (graph.clone(), registry.downgrade());
            move |global| {
                if global.type_ == ObjectType::Metadata
                    && global.props.and_then(|props| props.get("metadata.name")) == Some("default")
                    && let Some(metadata) = registry.upgrade().and_then(|registry| registry.bind(global).ok())
                {
                    let listener = follow_default(&metadata, Rc::downgrade(&graph));
                    graph.borrow_mut().metadata = Some((listener, metadata));
                }
                graph.borrow_mut().add(global);
            }
        })
        .global_remove({
            let graph = graph.clone();
            move |id| graph.borrow_mut().remove(id)
        })
        .register();

    let stream = pw::stream::StreamBox::new(
        &core,
        "What this computer plays",
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
            *pw::keys::APP_NAME => "CleanDesk",
            *pw::keys::NODE_NAME => "cleandesk-sound",
            *pw::keys::NODE_DESCRIPTION => "CleanDesk",
            // How much to get at once, at most. Music players ask for a lot, and we would get as much.
            *pw::keys::NODE_LATENCY => format!("1024/{RATE}"),
            "node.autoconnect" => "false",
        },
    )?;
    let _listener = stream
        .add_local_listener_with_user_data(samples.clone())
        .state_changed({
            let problem = problem.clone();
            move |_, _, _, new| {
                if let pw::stream::StreamState::Error(e) = new {
                    *problem.borrow_mut() = Some(e);
                }
            }
        })
        .process(|stream, samples| {
            while let Some(mut buffer) = stream.dequeue_buffer() {
                let Some(data) = buffer.datas_mut().first_mut() else { continue };
                let (start, length) = (data.chunk().offset() as usize, data.chunk().size() as usize);
                let bytes = data.data().and_then(|bytes| bytes.get(start..start.checked_add(length)?));
                if let Some(bytes) = bytes.filter(|bytes| !bytes.is_empty()) {
                    let value = |bytes: &[u8; 4]| f32::from_le_bytes(*bytes);
                    let pairs = bytes.as_chunks::<4>().0.as_chunks::<2>().0;
                    samples.send(pairs.iter().map(|[left, right]| [value(left), value(right)]).collect());
                }
            }
        })
        .register()?;
    let bytes = format()?;
    let mut params = [Pod::from_bytes(&bytes).context("building the sound format")?];
    stream.connect(Direction::Input, None, pw::stream::StreamFlags::MAP_BUFFERS, &mut params)?;

    let mut links = Links::default();
    let (mut found, mut missing_since) = (false, Instant::now());
    while samples.wanted() {
        mainloop.loop_().iterate(pw::loop_::Timeout::Finite(Duration::from_millis(50)));
        if let Some(problem) = problem.borrow_mut().take() {
            bail!(problem);
        }
        if links.update(&core, &graph.borrow(), stream.node_id()) {
            (found, missing_since) = (true, Instant::now());
        } else if missing_since.elapsed() > if found { GIVE_UP_AFTER } else { FIRST_OUTPUT } {
            bail!("the computer has no sound output that PipeWire knows");
        }
    }
    Ok(())
}

/// Stereo at the rate that we send.
fn format() -> Result<Vec<u8>> {
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(size_of::<Sample>() as u32 / 4);
    let mut position = [0; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    position[..2].copy_from_slice(&[spa::sys::SPA_AUDIO_CHANNEL_FL, spa::sys::SPA_AUDIO_CHANNEL_FR]);
    info.set_position(position);
    let format = Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    let bytes = PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(format))
        .context("building the sound format")?
        .0;
    Ok(bytes.into_inner())
}

/// Notes which output the user has chosen, now and later. The graph has the listener, so this must not keep it.
fn follow_default(metadata: &Metadata, graph: Weak<RefCell<Graph>>) -> MetadataListener {
    metadata
        .add_listener_local()
        .property(move |_, key, _, value| {
            // Without a key, everything was removed.
            if key.is_none_or(|key| key == "default.audio.sink") {
                let value = value.and_then(|value| serde_json::from_str::<serde_json::Value>(value).ok());
                let name = value.and_then(|value| Some(value.get("name")?.as_str()?.to_owned()));
                if let Some(graph) = graph.upgrade() {
                    graph.borrow_mut().default = name;
                }
            }
            0
        })
        .register()
}

/// What we have to know about the things in PipeWire. Everything there has a number.
#[derive(Default)]
struct Graph {
    /// The name of the output that the user has chosen.
    default: Option<String>,
    /// Outputs with their names.
    outputs: BTreeMap<u32, String>,
    ports: BTreeMap<u32, Port>,
    /// The listener is first, because it has to go first.
    metadata: Option<(MetadataListener, Metadata)>,
}

struct Port {
    node: u32,
    kind: PortKind,
    /// Such as `FL` for front left.
    channel: String,
}

#[derive(PartialEq)]
enum PortKind {
    /// Gives back what an output plays.
    Monitor,
    /// Takes sound.
    In,
}

impl Graph {
    fn add(&mut self, global: &GlobalObject<&DictRef>) {
        let Some(props) = global.props else { return };
        match global.type_ {
            // Some devices are an output and a microphone in one. Their ports say which is which.
            ObjectType::Node
                if matches!(props.get(*pw::keys::MEDIA_CLASS), Some("Audio/Sink" | "Audio/Duplex")) =>
            {
                if let Some(name) = props.get(*pw::keys::NODE_NAME) {
                    self.outputs.insert(global.id, name.to_owned());
                }
            }
            ObjectType::Port => {
                let kind = match (props.get("port.direction"), props.get("port.monitor")) {
                    (Some("out"), Some("true")) => PortKind::Monitor,
                    (Some("in"), _) => PortKind::In,
                    // Such as those of a microphone.
                    _ => return,
                };
                let Some(node) = props.get("node.id").and_then(|id| id.parse().ok()) else { return };
                let channel = props.get("audio.channel").unwrap_or_default().to_owned();
                self.ports.insert(global.id, Port { node, kind, channel });
            }
            _ => {}
        }
    }

    fn remove(&mut self, id: u32) {
        self.outputs.remove(&id);
        self.ports.remove(&id);
    }

    /// Which ports to connect so that the node `ours` hears the output that the user has chosen.
    fn wanted(&self, ours: u32) -> Vec<Connection> {
        let output = self.outputs.iter().find(|(_, name)| Some(*name) == self.default.as_ref());
        let Some((&output, _)) = output else { return Vec::new() };
        let of = |node: u32, kind: PortKind| {
            self.ports.iter().filter(move |(_, port)| port.node == node && port.kind == kind)
        };
        let mut wanted = Vec::new();
        for (&from, monitor) in of(output, PortKind::Monitor) {
            for (&to, port) in of(ours, PortKind::In) {
                if sides(&monitor.channel).contains(&&*port.channel) {
                    wanted.push(Connection { from: (output, from), to: (ours, to) });
                }
            }
        }
        wanted
    }
}

/// Where a channel of an output is heard in stereo. PipeWire adds up what comes together.
fn sides(channel: &str) -> &'static [&'static str] {
    match channel {
        "FL" | "SL" | "RL" | "FLC" | "RLC" | "TFL" | "TRL" | "AUX0" => &["FL"],
        "FR" | "SR" | "RR" | "FRC" | "RRC" | "TFR" | "TRR" | "AUX1" => &["FR"],
        "MONO" | "FC" | "RC" => &["FL", "FR"],
        // Deep effects, which stereo leaves out, and further outputs of a mixer.
        _ => &[],
    }
}

/// Two ports with the nodes that they belong to.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Connection {
    from: (u32, u32),
    to: (u32, u32),
}

/// The connections that we have made. They go away when dropped.
#[derive(Default)]
struct Links {
    made: Vec<Connection>,
    links: Vec<Link>,
}

impl Links {
    /// Returns whether there is an output to hear.
    fn update(&mut self, core: &pw::core::Core, graph: &Graph, ours: u32) -> bool {
        let wanted = graph.wanted(ours);
        if wanted != self.made {
            self.links.clear();
            for Connection { from, to } in &wanted {
                let link = core.create_object::<Link>(
                    "link-factory",
                    &properties! {
                        "link.output.node" => from.0.to_string(),
                        "link.output.port" => from.1.to_string(),
                        "link.input.node" => to.0.to_string(),
                        "link.input.port" => to.1.to_string(),
                        // Does not wake up the device if nothing plays.
                        "link.passive" => "true",
                    },
                );
                // If it fails, that output is about to go away.
                self.links.extend(link);
            }
            info!(output = graph.default, "listening to {} channels", wanted.len());
            self.made = wanted;
        }
        !self.made.is_empty()
    }
}
