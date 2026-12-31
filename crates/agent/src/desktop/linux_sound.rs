//! What the computer plays, from PipeWire.
//!
//! Outputs have a monitor there, which gives back what goes into them. Usually a desktop's session manager connects a
//! program that records, and it takes a microphone if there is no monitor or if the user once chose that. So we do not
//! let it, and make the connections ourselves: only with ports that are marked as a monitor. Nothing is passed on before
//! PipeWire has confirmed that this is what we are connected with.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use cleandesk_audio::{Patience, RATE, Sample};
use pipewire as pw;
use pw::link::{Link, LinkListener};
use pw::metadata::{Metadata, MetadataListener};
use pw::properties::properties;
use pw::proxy::{ProxyListener, ProxyT};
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

/// How long to wait for an output at the start. PipeWire only has to tell us about it.
const FIRST_OUTPUT: Duration = Duration::from_secs(2);
/// How long a connection has until we make it again.
const RETRY: Duration = Duration::from_millis(500);

pub fn capture(samples: &Samples) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None).context("PipeWire does not run on this computer")?;
    let problem = Rc::new(RefCell::new(None));
    let refusal = Rc::new(RefCell::new("no answer".to_owned()));
    let _core_listener = core
        .add_listener_local()
        .error({
            let (problem, refusal) = (problem.clone(), refusal.clone());
            move |id, _, _, message| {
                if id == pw::core::PW_ID_CORE {
                    *problem.borrow_mut() = Some(format!("PipeWire has stopped: {message}"));
                } else {
                    // About a single object, such as a link to an output that is gone by now.
                    *refusal.borrow_mut() = message.to_owned();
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
    let mut links = Links::default();
    let confirmed = links.confirmed.clone();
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
        .process(move |stream, samples| {
            while let Some(mut buffer) = stream.dequeue_buffer() {
                if !confirmed.get() {
                    continue;
                }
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

    let mut patience = Patience::new(FIRST_OUTPUT);
    while samples.wanted() {
        mainloop.loop_().iterate(pw::loop_::Timeout::Finite(Duration::from_millis(50)));
        if let Some(problem) = problem.borrow_mut().take() {
            bail!(problem);
        }
        if links.update(&core, &graph, stream.node_id())? {
            patience.runs();
        } else if patience.is_over() {
            if links.wanted.is_empty() {
                bail!("the computer has no sound output that PipeWire knows");
            }
            bail!("PipeWire does not connect us with the sound output: {}", refusal.borrow());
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
        .property(move |subject, key, _, value| {
            // Others are about single streams. Without a key, everything about the subject was removed.
            if subject == pw::core::PW_ID_CORE && key.is_none_or(|key| key == "default.audio.sink") {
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
    /// Such as that of a microphone.
    Other,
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
                    _ => PortKind::Other,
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
        let Some((&output, name)) = output else { return Vec::new() };
        let of = |node: u32, kind: PortKind| {
            self.ports.iter().filter(move |(_, port)| port.node == node && port.kind == kind)
        };
        let mut wanted = Vec::new();
        for (&from, monitor) in of(output, PortKind::Monitor) {
            for (&to, port) in of(ours, PortKind::In) {
                if sides(&monitor.channel).contains(&&*port.channel) {
                    wanted.push(Connection { output: name.clone(), from, to: (ours, to) });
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

/// Two ports.
#[derive(PartialEq, Debug)]
struct Connection {
    /// The name of the output that `from` belongs to. PipeWire gives numbers to something else once they are free, which
    /// can be a microphone. With the name, it refuses that, because the port then belongs to something else.
    output: String,
    from: u32,
    /// Our own node and port, which stay the same.
    to: (u32, u32),
}

/// The connections that we want, and have if PipeWire plays along. They go away when dropped.
#[derive(Default)]
struct Links {
    wanted: Vec<Connection>,
    made: Vec<Made>,
    made_at: Option<Instant>,
    /// All of them are there, and come from the monitor of the output. Without that, nothing may be passed on.
    confirmed: Rc<Cell<bool>>,
}

struct Made {
    state: Rc<Cell<State>>,
    /// These are first, because they have to go first.
    _listeners: (LinkListener, ProxyListener),
    _link: Link,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Asked,
    FromOutput,
    FromOther,
    Failed,
}

impl Links {
    /// Returns whether we are connected with the output.
    fn update(&mut self, core: &pw::core::Core, graph: &Rc<RefCell<Graph>>, ours: u32) -> Result<bool> {
        if self.made.iter().any(|made| made.state.get() == State::FromOther) {
            // Cannot happen. If it does, what comes from there must not be passed on later either.
            bail!("PipeWire has connected us with something that is not the sound output");
        }
        let wanted = graph.borrow().wanted(ours);
        let connected = |links: &Self| {
            !links.wanted.is_empty()
                && links.made.len() == links.wanted.len()
                && links.made.iter().all(|made| made.state.get() == State::FromOutput)
        };
        let late = self.made_at.is_none_or(|made_at| made_at.elapsed() > RETRY);
        if wanted != self.wanted || (!wanted.is_empty() && !connected(self) && late) {
            self.confirmed.set(false);
            self.made.clear();
            self.made.extend(wanted.iter().filter_map(|connection| connection.make(core, graph).ok()));
            self.made_at = Some(Instant::now());
            info!(output = graph.borrow().default, "listening to {} channels", wanted.len());
            self.wanted = wanted;
        }
        self.confirmed.set(connected(self));
        Ok(self.confirmed.get())
    }
}

impl Connection {
    fn make(&self, core: &pw::core::Core, graph: &Rc<RefCell<Graph>>) -> Result<Made, pw::Error> {
        let link = core.create_object::<Link>(
            "link-factory",
            &properties! {
                "link.output.node" => &*self.output,
                "link.output.port" => self.from.to_string(),
                "link.input.node" => self.to.0.to_string(),
                "link.input.port" => self.to.1.to_string(),
                // Does not wake up the device if nothing plays.
                "link.passive" => "true",
            },
        )?;
        let state = Rc::new(Cell::new(State::Asked));
        let listener = link
            .add_listener_local()
            .info({
                let (state, graph, output) = (state.clone(), graph.clone(), self.output.clone());
                move |info| {
                    if info.as_raw().state == pw::sys::pw_link_state_PW_LINK_STATE_ERROR {
                        state.set(State::Failed);
                    } else if state.get() == State::Asked {
                        // The port keeps its number for as long as the link is there.
                        let graph = graph.borrow();
                        state.set(match graph.ports.get(&info.output_port_id()) {
                            // The port alone does not say enough: those of virtual microphones are monitors too.
                            Some(port)
                                if port.kind == PortKind::Monitor
                                    && graph.outputs.get(&port.node) == Some(&output) =>
                            {
                                State::FromOutput
                            }
                            Some(_) => State::FromOther,
                            // Gone again.
                            None => State::Failed,
                        });
                    }
                }
            })
            .register();
        let removed = link
            .upcast_ref()
            .add_listener_local()
            .removed({
                let state = state.clone();
                move || state.set(State::Failed)
            })
            .register();
        Ok(Made { state, _listeners: (listener, removed), _link: link })
    }
}
