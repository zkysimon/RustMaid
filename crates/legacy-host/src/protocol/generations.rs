//! The parent multiplexes generation-scoped JSON frames on the original private
//! pipes. Each generation gets its own managed SDK clients, asyncio loop, RPC
//! endpoint and shutdown. Only the interpreter and imported libraries are warm.
use super::{invalid, Output, Wire, MAX_FRAME};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, BufRead, BufReader, Read},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
};

pub(crate) enum Input {
    Stdio(File),
    Hosted {
        frames: Mutex<mpsc::Receiver<Vec<u8>>>,
        opening: u64,
        ready: Arc<AtomicBool>,
        staged: bool,
    },
}

impl Input {
    pub(super) fn staged(&self) -> bool {
        match self {
            Self::Stdio(_) => std::env::var("PAGERMAID_LEGACY_STAGED_RELOAD").as_deref() == Ok("1"),
            Self::Hosted { staged, .. } => *staged,
        }
    }

    pub(super) fn ready(&self, output: &Output, snapshot: Value) -> PyResult<()> {
        match self {
            Self::Stdio(_) => output.emit(snapshot),
            Self::Hosted { opening, ready, .. } => {
                let control = Output {
                    generation: None,
                    ..output.clone()
                };
                control.emit(json!({"type":"result","id":opening,"actions":[],"stop":false,"generation_ready":snapshot}))?;
                ready.store(true, Ordering::Release);
                Ok(())
            }
        }
    }

    pub(super) fn frames(self) -> Frames {
        match self {
            Self::Stdio(file) => Frames::Pipe(BufReader::new(file)),
            Self::Hosted { frames, .. } => {
                Frames::Queue(frames.into_inner().expect("generation inbox"))
            }
        }
    }
}

pub(super) enum Frames {
    Pipe(BufReader<File>),
    Queue(mpsc::Receiver<Vec<u8>>),
}

impl Frames {
    pub(super) fn next_frame(&mut self) -> io::Result<Option<Vec<u8>>> {
        match self {
            Self::Queue(inbox) => Ok(inbox.recv().ok()),
            Self::Pipe(reader) => {
                let mut line = Vec::new();
                if reader
                    .by_ref()
                    .take(MAX_FRAME + 1)
                    .read_until(b'\n', &mut line)?
                    == 0
                {
                    return Ok(None);
                }
                if line.len() as u64 > MAX_FRAME || line.last() != Some(&b'\n') {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "oversized or unterminated worker frame",
                    ));
                }
                Ok(Some(line))
            }
        }
    }
}

pub(crate) fn run(
    py: Python<'_>,
    serve: &Py<PyAny>,
    root: PathBuf,
    input: Input,
    output: Output,
) -> PyResult<()> {
    let wire = Py::new(py, Wire::new(root, input, output))?;
    let coroutine = serve.call1(py, (&wire,))?;
    let result = py.import("asyncio")?.call_method1("run", (coroutine,));
    // SDK endpoints hold the wire. Break its return edges once shutdown has
    // drained the loop, including when importing a staged generation failed.
    let mut wire = wire.borrow_mut(py);
    wire.running.take();
    wire.forget_account();
    result.map(|_| ())
}

#[derive(Deserialize)]
struct Header<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    id: u64,
    target: Option<u64>,
    staged: Option<bool>,
    generation: Option<u64>,
}

struct Session {
    input: mpsc::SyncSender<Vec<u8>>,
    closing: Arc<AtomicBool>,
    thread: thread::JoinHandle<()>,
}

impl Session {
    fn open(
        root: PathBuf,
        output: &Output,
        serve: &Py<PyAny>,
        id: u64,
        target: u64,
        staged: bool,
    ) -> PyResult<Self> {
        // Allow an entire dispatch and observation wave plus their cancels,
        // RPC results and control traffic to reach the generation reader.
        let (tx, rx) = mpsc::sync_channel(
            4 * pagermaid_model::worker::MAX_CONCURRENCY
                + pagermaid_model::worker::MAX_PENDING_RPCS
                + 4,
        );
        let ready = Arc::new(AtomicBool::new(false));
        let closing = Arc::new(AtomicBool::new(false));
        let stopping = closing.clone();
        let input = Input::Hosted {
            frames: Mutex::new(rx),
            opening: id,
            ready: ready.clone(),
            staged,
        };
        let out = Output {
            generation: Some(target),
            ..output.clone()
        };
        let control = output.clone();
        let serve = Python::with_gil(|py| serve.clone_ref(py));
        let thread = thread::Builder::new()
            .name(format!("plugin-generation-{target}"))
            .spawn(move || {
                let result = Python::with_gil(|py| {
                    run(py, &serve, root, input, out).inspect_err(|error| error.display(py))
                });
                if !ready.load(Ordering::Acquire) {
                    let error = result
                        .as_ref()
                        .err()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| "generation exited before ready".into());
                    let _ = control.emit(json!({"type":"error","id":id,"error":error}));
                } else if !stopping.load(Ordering::Acquire) {
                    let _ = control.emit(json!({"type":"generation_exited","generation":target}));
                }
            })?;
        Ok(Self {
            input: tx,
            closing,
            thread,
        })
    }

    fn close(self, output: Output, id: u64) -> thread::JoinHandle<()> {
        // Other generations must still be able to make RPCs during shutdown.
        self.closing.store(true, Ordering::Release);
        drop(self.input);
        thread::spawn(move || {
            let result = self
                .thread
                .join()
                .map_err(|_| PyRuntimeError::new_err("generation thread panicked"));
            let reply = match result {
                Ok(()) => json!({"type":"result","id":id,"actions":[],"stop":false}),
                Err(error) => json!({"type":"error","id":id,"error":error.to_string()}),
            };
            let _ = output.emit(reply);
        })
    }
}

pub(crate) fn serve(root: PathBuf, input: File, output: &Output, serve: Py<PyAny>) -> PyResult<()> {
    const LIMIT: usize = 32;
    let mut live = HashMap::<u64, Session>::new();
    let mut retiring = Vec::<thread::JoinHandle<()>>::new();
    let mut frames = Frames::Pipe(BufReader::new(input));
    output.emit(json!({"type":"ready","registrations":[],"generation_host_v1":true}))?;
    while let Some(line) = frames.next_frame()? {
        let header: Header = serde_json::from_slice(&line).map_err(invalid)?;
        let id = header.id;
        if let Some(gen) = header.generation {
            let reply = matches!(header.kind, "rpc_result" | "cancel_callback");
            if live
                .get(&gen)
                .is_some_and(|session| session.input.send(line).is_ok())
            {
                continue;
            }
            // A backend completion can race retirement of its generation.
            if !reply {
                output.emit(json!({"type":"error","id":id,"generation":gen,"error":"generation unavailable"}))?;
            }
            continue;
        }
        let target = header
            .target
            .ok_or_else(|| PyValueError::new_err("missing generation id"))?;
        retiring.retain(|task| !task.is_finished());
        match header.kind {
            "open_generation" => {
                if live.len() + retiring.len() >= LIMIT || live.contains_key(&target) {
                    output
                        .emit(json!({"type":"error","id":id,"error":"generation unavailable"}))?;
                    continue;
                }
                let staged = header
                    .staged
                    .ok_or_else(|| PyValueError::new_err("missing startup mode"))?;
                let session = Session::open(root.clone(), output, &serve, id, target, staged)?;
                live.insert(target, session);
            }
            "close_generation" => {
                let Some(session) = live.remove(&target) else {
                    output.emit(json!({"type":"result","id":id,"actions":[],"stop":false}))?;
                    continue;
                };
                retiring.push(session.close(output.clone(), id));
            }
            _ => return Err(PyValueError::new_err("unknown generation control request")),
        }
    }
    let remaining: Vec<_> = live.into_values().map(|session| session.thread).collect();
    for task in remaining {
        let _ = task.join();
    }
    for task in retiring {
        let _ = task.join();
    }
    Ok(())
}
