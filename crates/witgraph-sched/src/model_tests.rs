//! The scheduler under random events, in any order a host could produce them: runs
//! returning, generations finishing or faulting, feedback latching, host writes,
//! reruns, cancels, shutdowns, restores, reports from a dropped generation, and
//! ticks dropped at any point. The tests elsewhere pin chosen interleavings; this
//! holds every interleaving a seed comes up with to what must always be so:
//!
//! - no island has two generations in flight;
//! - an island starting on latched inputs has all of its required external inputs;
//! - what runs at once fits its resource claims;
//! - an island never starts while an upstream writer of one of its inputs is still
//!   awaiting;
//! - feedback is latched only when buffered;
//! - once everything in flight finishes, the graph settles and can still run.
//!
//! A failure names its seed. `WITGRAPH_MODEL_SEEDS` runs more of them.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

use futures::FutureExt;
use futures::channel::mpsc::UnboundedSender;
use futures::channel::oneshot;
use witgraph_ir::{
    ComponentContract, ComponentRef, FeedbackIdx, Graph, InputIdx, NodeId, PortDef, PortKind,
    PortRef, PortSet, PortTable, ResourceClaim, Type,
};

use crate::control::{ControlEvent, ControlKind, SchedulerCore};
use crate::executor::{
    DataPlane, GenerationFuture, Latched, LiveIsland, Outcome, Returned, StartGeneration,
};
use crate::island::Replay;
use crate::plan::RunShape;
use crate::{NodeFault, Perf, TickResult};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).unwrap()
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> Option<T> {
        (!items.is_empty()).then(|| items[self.below(items.len())])
    }
}

/// One generation currently in flight on the scripted plane.
struct ActiveGen {
    island: usize,
    generation: u64,
    members: Vec<NodeId>,
    returned: Vec<bool>,
    finish: Option<oneshot::Sender<Outcome<Box<dyn LiveIsland>>>>,
}

struct PlaneState {
    ports: Arc<PortTable>,
    /// Island indices of `{p, q}` and `{v}` (sharing `gpu`: 0.6 + 0.6 > 1.0).
    pq_island: usize,
    v_island: usize,
    /// Required external inputs per island.
    required: Vec<Vec<InputIdx>>,
    /// Per island: upstream `(island, member_index)` writers over non-feedback connections.
    upstream_writers: Vec<Vec<(usize, usize)>>,
    /// Generations currently in flight, by island index.
    active: BTreeMap<usize, ActiveGen>,
    /// Previous `(island, generation)` pairs, for injecting late events.
    ended: Vec<(usize, u64)>,
    /// Inputs currently holding a value.
    present: BTreeSet<InputIdx>,
    /// Feedback connections currently buffered.
    buffered: BTreeSet<FeedbackIdx>,
    /// Scripted latch outcomes (`None` falls back to `Unchanged`).
    latch_outcomes: VecDeque<Latched>,
    /// First invariant violation observed inside a `DataPlane` callback.
    violation: Option<String>,
}

impl PlaneState {
    fn note_violation(&mut self, message: impl Into<String>) {
        if self.violation.is_none() {
            self.violation = Some(message.into());
        }
    }

    fn start(&mut self, start: StartGeneration) -> GenerationFuture<Box<dyn LiveIsland>> {
        let island = start.plan.index;
        if self.active.contains_key(&island) {
            self.note_violation(format!(
                "island {island} started with a generation in flight"
            ));
        }
        if !start.replay
            && let Some(&input) = self.required[island]
                .iter()
                .find(|input| !self.present.contains(input))
        {
            self.note_violation(format!(
                "island {island} started on latched inputs without required input {input:?}"
            ));
        }
        // Check upstream writers: none may still be awaiting in an active upstream island.
        if let Some(&(up_island, up_member)) =
            self.upstream_writers[island]
                .iter()
                .find(|&&(up_island, up_member)| {
                    self.active
                        .get(&up_island)
                        .is_some_and(|active| !active.returned[up_member])
                })
        {
            self.note_violation(format!(
                "island {island} started while upstream ({up_island}, member {up_member}) is still awaiting"
            ));
        }
        let (tx, rx) = oneshot::channel();
        let members = start
            .plan
            .members
            .iter()
            .map(|m| m.node.clone())
            .collect::<Vec<_>>();
        let returned = vec![false; members.len()];
        self.active.insert(
            island,
            ActiveGen {
                island,
                generation: start.number,
                members,
                returned,
                finish: Some(tx),
            },
        );
        if self.active.contains_key(&self.pq_island) && self.active.contains_key(&self.v_island) {
            self.note_violation("`{p, q}` and `v` ran at once, past their gpu claims");
        }
        async move {
            match rx.await {
                Ok(outcome) => outcome,
                Err(_) => futures::future::pending().await,
            }
        }
        .boxed()
    }
}

/// A data plane that does nothing until the test answers for it.
#[derive(Clone)]
struct Plane {
    state: Arc<Mutex<PlaneState>>,
    events: UnboundedSender<ControlEvent>,
}

impl DataPlane for Plane {
    fn run(
        &self,
        _island: Box<dyn LiveIsland>,
        start: StartGeneration,
    ) -> GenerationFuture<Box<dyn LiveIsland>> {
        self.state.lock().unwrap().start(start)
    }

    fn rebuild_and_run(&self, start: StartGeneration) -> GenerationFuture<Box<dyn LiveIsland>> {
        self.state.lock().unwrap().start(start)
    }

    fn generation_ended(&self, island: usize) {
        let mut state = self.state.lock().unwrap();
        if let Some(ended) = state.active.remove(&island) {
            state.ended.push((ended.island, ended.generation));
            if state.ended.len() > 32 {
                state.ended.remove(0);
            }
        }
    }

    fn latch_feedback(&self, connection: FeedbackIdx) -> Latched {
        let mut state = self.state.lock().unwrap();
        if !state.buffered.remove(&connection) {
            state.note_violation(format!("latched {connection:?}, with nothing buffered"));
        }
        let outcome = state
            .latch_outcomes
            .pop_front()
            .unwrap_or(Latched::Unchanged);
        let to = state.ports.feedback()[connection].to;
        match outcome {
            Latched::Unchanged => {}
            Latched::Changed => {
                state.present.insert(to);
            }
            Latched::Cleared => {
                state.present.remove(&to);
            }
        }
        outcome
    }

    fn drop_feedback(&self, connection: FeedbackIdx) {
        self.state.lock().unwrap().buffered.remove(&connection);
    }
}

fn contract(world: &str, inputs: Vec<PortDef>, outputs: Vec<PortDef>) -> ComponentContract {
    ComponentContract {
        id: ComponentRef {
            content_hash: Some("cc".into()),
            ..(format!("test:nodes/{world}@0.1.0").parse().unwrap())
        },
        inputs,
        outputs,
        capabilities: vec![],
        docs: None,
    }
}

fn value(name: &str) -> PortDef {
    PortDef::new(name, PortKind::Value, Type::U32)
}

fn stream(name: &str) -> PortDef {
    PortDef::new(name, PortKind::Stream, Type::U32)
}

/// Every kind of thing a graph holds, in a few nodes:
///
/// - `a -> b` by a required input, and `b` feeding back into `c`'s required one;
/// - `c`'s other input for the host to write;
/// - `p -> q` over a stream (one island), `q` reading `c` too, and `p` and `v` sharing
///   a resource.
fn graph() -> witgraph_ir::CompiledGraph {
    let source = contract("source", vec![value("x").optional()], vec![value("out")]);
    let middle = contract("middle", vec![value("in")], vec![value("out")]);
    let looped = contract(
        "looped",
        vec![value("in"), value("x").optional()],
        vec![value("out")],
    );
    let head = contract("head", vec![], vec![stream("s")]);
    let tail = contract("tail", vec![stream("s"), value("x").optional()], vec![]);
    let contracts = [
        source.clone(),
        middle.clone(),
        looped.clone(),
        head.clone(),
        tail.clone(),
    ];
    let claim = || ResourceClaim::new(0.6).unwrap();
    Graph::builder("model")
        .add_component(&source)
        .add_component(&middle)
        .add_component(&looped)
        .add_component(&head)
        .add_component(&tail)
        .add_node("a", source.id.clone())
        .add_node("b", middle.id.clone())
        .add_node("c", looped.id.clone())
        .add_node("p", head.id.clone())
        .add_node("q", tail.id.clone())
        .add_node("v", source.id.clone())
        .connect("ab", PortRef::new("a", "out"), PortRef::new("b", "in"))
        .connect_feedback("bc", PortRef::new("b", "out"), PortRef::new("c", "in"))
        .connect("pq", PortRef::new("p", "s"), PortRef::new("q", "s"))
        .connect("cq", PortRef::new("c", "out"), PortRef::new("q", "x"))
        .set_resource("p", "gpu", claim())
        .unwrap()
        .set_resource("v", "gpu", claim())
        .unwrap()
        .build()
        .compile(&contracts)
        .unwrap()
}

struct Model {
    core: SchedulerCore<Plane>,
    plane: Plane,
    seed: u64,
    log: Vec<String>,
}

impl Model {
    fn new(seed: u64) -> Self {
        let compiled = graph();
        let islands: Vec<(Box<dyn LiveIsland>, Vec<RunShape>)> = compiled
            .islands()
            .iter()
            .map(|members| {
                let shapes = members
                    .iter()
                    .map(|node| {
                        let contract = compiled.contract_for(node).unwrap();
                        RunShape {
                            inputs: (!contract.inputs.is_empty()).then(|| {
                                contract.inputs.iter().map(|p| p.name.to_string()).collect()
                            }),
                            has_result: !contract.outputs.is_empty(),
                        }
                    })
                    .collect();
                (Box::new(()) as Box<dyn LiveIsland>, shapes)
            })
            .collect();
        let mut plane_slot: Option<Plane> = None;
        let core = SchedulerCore::new(
            compiled,
            Arc::new(Perf),
            islands,
            1000,
            |compiled, ports, plans, events| {
                let pq_island = compiled.island_of(&"p".into()).unwrap();
                let v_island = compiled.island_of(&"v".into()).unwrap();
                let required = plans.iter().map(|p| p.required_inputs()).collect();
                let mut member_pos: BTreeMap<NodeId, (usize, usize)> = BTreeMap::new();
                for (island, plan) in plans.iter().enumerate() {
                    for (pos, member) in plan.members.iter().enumerate() {
                        member_pos.insert(member.node.clone(), (island, pos));
                    }
                }
                let mut upstream_writers = vec![Vec::new(); plans.len()];
                for resolved in compiled.connections() {
                    if resolved.connection.feedback {
                        continue;
                    }
                    let (from_i, from_m) = member_pos[&resolved.connection.from.node];
                    let (to_i, _) = member_pos[&resolved.connection.to.node];
                    if from_i != to_i {
                        upstream_writers[to_i].push((from_i, from_m));
                    }
                }
                let plane = Plane {
                    state: Arc::new(Mutex::new(PlaneState {
                        ports: ports.clone(),
                        pq_island,
                        v_island,
                        required,
                        upstream_writers,
                        active: BTreeMap::new(),
                        ended: Vec::new(),
                        present: BTreeSet::new(),
                        buffered: BTreeSet::new(),
                        latch_outcomes: VecDeque::new(),
                        violation: None,
                    })),
                    events,
                };
                plane_slot = Some(plane.clone());
                plane
            },
        )
        .unwrap();
        Self {
            core,
            plane: plane_slot.unwrap(),
            seed,
            log: Vec::new(),
        }
    }

    fn fail(&self, message: &str) -> ! {
        let tail = self.log.len().saturating_sub(40);
        panic!(
            "seed {}: {message}\nlast steps:\n  {}",
            self.seed,
            self.log[tail..].join("\n  ")
        );
    }

    fn erased(&mut self) -> &mut SchedulerCore<dyn DataPlane> {
        &mut self.core
    }

    fn check(&self) {
        let state = self.plane.state.lock().unwrap();
        if let Some(violation) = &state.violation {
            let message = violation.clone();
            drop(state);
            self.fail(&message);
        }
        if self.core.running != state.active.len() {
            let message = format!(
                "core.running ({}) != active generations ({})",
                self.core.running,
                state.active.len()
            );
            drop(state);
            self.fail(&message);
        }
    }

    fn input(&self, node: &str, port: &str) -> InputIdx {
        self.core.ports.input(&node.into(), &port.into()).unwrap()
    }

    fn feedback(&self, id: &str) -> FeedbackIdx {
        self.core.ports.feedback_index(&id.into()).unwrap()
    }

    /// Emits `RunReturned` for a random awaiting member of an active generation.
    fn return_member(&mut self, rng: &mut Rng, changes: bool) {
        let candidates: Vec<(usize, usize, u64, NodeId)> = {
            let state = self.plane.state.lock().unwrap();
            state
                .active
                .values()
                .flat_map(|active| {
                    active
                        .returned
                        .iter()
                        .enumerate()
                        .filter(|(_, done)| !**done)
                        .map(|(m, _)| {
                            (
                                active.island,
                                m,
                                active.generation,
                                active.members[m].clone(),
                            )
                        })
                })
                .collect()
        };
        let Some(&(island, member, generation, ref node)) =
            (!candidates.is_empty()).then(|| &candidates[rng.below(candidates.len())])
        else {
            return;
        };
        let mut returned = Returned::default();
        let mut state = self.plane.state.lock().unwrap();
        if let Some(active) = state.active.get_mut(&island) {
            active.returned[member] = true;
        }
        match node.as_str() {
            "a" if changes || rng.below(2) == 0 => {
                let input = self.input("b", "in");
                returned.inputs_changed.push(input);
                state.present.insert(input);
            }
            "b" if changes || rng.below(2) == 0 => {
                let conn = self.feedback("bc");
                returned.feedback_buffered.push(conn);
                state.buffered.insert(conn);
            }
            "c" if changes || rng.below(2) == 0 => {
                let input = self.input("q", "x");
                if !changes && rng.below(4) == 0 && state.present.contains(&input) {
                    returned.inputs_cleared.push(input);
                    state.present.remove(&input);
                } else {
                    returned.inputs_changed.push(input);
                    state.present.insert(input);
                }
            }
            "p" => {
                let input = self.input("q", "s");
                returned.inputs_recorded.push(input);
                state.present.insert(input);
            }
            _ => {}
        }
        drop(state);
        self.log.push(format!(
            "  returned {node} (island {island}, gen {generation}): {returned:?}"
        ));
        let _ = self.plane.events.unbounded_send(ControlEvent {
            island,
            generation,
            kind: ControlKind::RunReturned { member, returned },
        });
    }

    /// Finishes a random active generation with `Ok`, a trap, or a fatal abort.
    fn finish_generation(&mut self, rng: &mut Rng, allow_fault: bool) {
        let island = {
            let state = self.plane.state.lock().unwrap();
            let keys: Vec<usize> = state.active.keys().copied().collect();
            rng.pick(&keys)
        };
        let Some(island) = island else {
            return;
        };
        // If finishing normally, return any still-awaiting members first so the plane
        // behaves like a real executor.
        let outcome = if allow_fault && rng.below(5) == 0 {
            if rng.below(3) == 0 {
                let culprit = {
                    let state = self.plane.state.lock().unwrap();
                    state.active[&island].members.first().cloned()
                };
                self.log
                    .push(format!("  finish island {island} with fatal ({culprit:?})"));
                Err((
                    NodeFault::Fatal {
                        message: "model fatal".into(),
                    },
                    culprit,
                ))
            } else {
                self.log.push(format!("  finish island {island} with trap"));
                Err((
                    NodeFault::WasmTrap {
                        message: "model trap".into(),
                    },
                    None,
                ))
            }
        } else {
            self.log.push(format!("  finish island {island} ok"));
            Ok(Box::new(()) as Box<dyn LiveIsland>)
        };
        let tx = {
            let mut state = self.plane.state.lock().unwrap();
            state
                .active
                .get_mut(&island)
                .and_then(|active| active.finish.take())
        };
        if let Some(tx) = tx {
            let _ = tx.send(outcome);
        }
    }

    /// Writes or clears a host-writable input.
    fn host_write(&mut self, rng: &mut Rng) {
        let names = [("a", "x"), ("c", "in"), ("c", "x"), ("v", "x")];
        let (node, port) = names[rng.below(names.len())];
        let input = self.input(node, port);
        let clear = rng.below(4) == 0;
        self.log
            .push(format!("host write {node}.{port} clear={clear}"));
        if clear {
            self.plane.state.lock().unwrap().present.remove(&input);
            self.erased().host_cleared(input);
        } else {
            self.plane.state.lock().unwrap().present.insert(input);
            self.erased().host_set(input);
        }
    }

    /// Restores the current host-visible state when nothing is in flight.
    fn restore(&mut self, rng: &mut Rng) {
        if self.core.running > 0 {
            self.log.push("restore skipped (running)".into());
            return;
        }
        let (presence, pending, islands) = {
            let state = self.plane.state.lock().unwrap();
            (
                state.present.iter().copied().collect::<Vec<_>>(),
                state.buffered.iter().copied().collect::<Vec<_>>(),
                self.core.slots.len(),
            )
        };
        let feedback_len = self.core.ports.feedback().len();
        let owed: Vec<(Option<Replay>, bool)> = (0..islands)
            .map(|_| {
                let replay = (rng.below(4) == 0).then(|| Replay {
                    stale: PortSet::new(feedback_len),
                });
                let queued = rng.below(2) == 0;
                (replay, queued)
            })
            .collect();
        self.log.push("restore".into());
        self.erased().apply_restore(&presence, &pending, owed);
    }

    fn step(&mut self, rng: &mut Rng) {
        // Queue a random outcome for the next feedback latch, if any occurs during tick.
        let latch = match rng.below(3) {
            0 => Latched::Unchanged,
            1 => Latched::Changed,
            _ => Latched::Cleared,
        };
        {
            let mut state = self.plane.state.lock().unwrap();
            state.latch_outcomes.clear();
            state.latch_outcomes.push_back(latch);
        }

        match rng.below(15) {
            0..=3 => {
                // Poll tick once (and drop it if still running: exercises tick_interrupted).
                self.log.push("tick (poll once)".into());
                let result = self.erased().tick().now_or_never();
                self.log.push(format!("  -> {result:?}"));
            }
            4..=6 => self.return_member(rng, false),
            7..=8 => self.finish_generation(rng, true),
            9 => self.host_write(rng),
            10 => {
                let names = ["a", "b", "c", "p", "q", "v"];
                let node = rng.pick(&names).unwrap();
                self.log.push(format!("rerun {node}"));
                self.erased().rerun(&node.into()).unwrap();
            }
            11 => {
                let names = ["a", "b", "c", "p", "q", "v"];
                let node = rng.pick(&names).unwrap();
                self.log.push(format!("cancel {node}"));
                self.erased().cancel(&node.into()).unwrap();
            }
            12 => match rng.below(3) {
                0 => {
                    self.log.push("shutdown".into());
                    self.erased().shutdown();
                }
                1 => self.restore(rng),
                _ => {
                    self.log.push("take_faults".into());
                    let _ = self.erased().take_faults();
                }
            },
            13 => {
                // A non-stateful event on a random active generation.
                let active = {
                    let state = self.plane.state.lock().unwrap();
                    let keys: Vec<(usize, u64)> = state
                        .active
                        .values()
                        .map(|g| (g.island, g.generation))
                        .collect();
                    rng.pick(&keys)
                };
                if let Some((island, generation)) = active {
                    let kind = if rng.below(2) == 0 {
                        ControlKind::RunStarted { member: 0 }
                    } else {
                        ControlKind::Rebuilt
                    };
                    self.log.push(format!(
                        "  event island {island} gen {generation}: {kind:?}"
                    ));
                    let _ = self.plane.events.unbounded_send(ControlEvent {
                        island,
                        generation,
                        kind,
                    });
                }
            }
            _ => {
                // A late report from a generation long gone: must be ignored.
                let old = {
                    let state = self.plane.state.lock().unwrap();
                    rng.pick(&state.ended)
                };
                if let Some((island, generation)) = old {
                    self.log
                        .push(format!("  late report island {island} gen {generation}"));
                    let _ = self.plane.events.unbounded_send(ControlEvent {
                        island,
                        generation,
                        kind: ControlKind::RunReturned {
                            member: 0,
                            returned: Returned::default(),
                        },
                    });
                }
            }
        }
        self.check();
    }

    /// Finishes everything in flight without changing outputs, until a tick is idle.
    fn settle(&mut self, rng: &mut Rng) {
        for _ in 0..500 {
            self.plane.state.lock().unwrap().latch_outcomes.clear();
            let active: Vec<usize> = self
                .plane
                .state
                .lock()
                .unwrap()
                .active
                .keys()
                .copied()
                .collect();
            for _ in active {
                self.finish_generation(rng, false);
            }
            self.log.push("tick, to settle".into());
            let tick = self.erased().tick().now_or_never();
            self.check();
            let idle = matches!(tick, Some(TickResult::Idle))
                && self.plane.state.lock().unwrap().active.is_empty();
            if idle {
                return;
            }
        }
        self.fail("never settled, with everything finished");
    }

    /// `v` has no required inputs and must start and finish when asked, however the
    /// graph got here.
    fn check_alive(&mut self, rng: &mut Rng) {
        let v_island = self.plane.state.lock().unwrap().v_island;
        self.erased().rerun(&"v".into()).unwrap();
        for _ in 0..500 {
            self.plane.state.lock().unwrap().latch_outcomes.clear();
            self.log.push("tick, to see `v` run".into());
            let _ = self.erased().tick().now_or_never();
            self.check();
            let saw_v = self
                .plane
                .state
                .lock()
                .unwrap()
                .active
                .contains_key(&v_island);
            if saw_v {
                self.settle(rng);
                return;
            }
            let active: Vec<usize> = self
                .plane
                .state
                .lock()
                .unwrap()
                .active
                .keys()
                .copied()
                .collect();
            for _ in active {
                self.finish_generation(rng, false);
            }
        }
        self.fail("`v` was asked to run, and never did");
    }
}

#[test]
fn every_order_of_events_keeps_the_scheduler_sound() {
    let seeds: u64 = std::env::var("WITGRAPH_MODEL_SEEDS")
        .ok()
        .map_or(400, |seeds| seeds.parse().unwrap());
    for seed in 1..=seeds {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut model = Model::new(seed);
        for _ in 0..150 {
            model.step(&mut rng);
        }
        model.settle(&mut rng);
        model.check_alive(&mut rng);
    }
}
