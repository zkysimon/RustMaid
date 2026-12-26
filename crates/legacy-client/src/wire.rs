use std::io::{self, Write};
use std::sync::Arc;

use pagermaid_model::{Action, Event};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{ClientError, DispatchResult, ReloadPhase, MAX_FRAME};

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Incoming {
    GenerationExited {
        generation: u64,
    },
    Ready,
    Result {
        id: u64,
        generation: Option<u64>,
        #[serde(flatten)]
        output: DispatchResult,
    },
    Error {
        id: u64,
        generation: Option<u64>,
        error: String,
    },
    Rpc {
        id: u64,
        callback_id: Option<u64>,
        generation: Option<u64>,
        action: Action,
    },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Outgoing<'a> {
    OpenGeneration {
        id: u64,
        target: u64,
        staged: bool,
    },
    CloseGeneration {
        id: u64,
        target: u64,
    },
    Lifecycle {
        id: u64,
        phase: ReloadPhase,
    },
    PluginUnload {
        id: u64,
        owner: &'a str,
        commit: bool,
    },
    PluginReconcile {
        id: u64,
        owner: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        token: Option<u64>,
    },
    PluginReconcileAll {
        id: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        token: Option<u64>,
    },
    CancelCallback {
        id: u64,
    },
    Ping {
        id: u64,
    },
    Dispatch {
        id: u64,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        observed: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        packet_id: Option<u64>,
        plugin: &'a str,
        handler: &'a str,
        event: &'a Event,
        #[serde(skip_serializing_if = "Option::is_none")]
        matched_prefix: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        matched_command: Option<&'a str>,
    },
    Language {
        id: u64,
        name: &'a str,
    },
    Evaluate {
        id: u64,
        packet_id: u64,
        event: &'a Event,
        code: &'a str,
    },
    Observe {
        id: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        packet_id: Option<u64>,
        event: &'a Event,
    },
    RpcResult {
        id: u64,
        #[serde(flatten)]
        reply: Reply<'a>,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum Reply<'a> {
    Value { value: &'a Value },
    Error { error: &'a str },
}

pub(crate) struct Reader<R> {
    input: BufReader<R>,
    line: Vec<u8>,
    last_size: usize,
}

impl<R: AsyncRead + Unpin> Reader<R> {
    pub fn new(input: R) -> Self {
        Self {
            input: BufReader::new(input),
            line: Vec::new(),
            last_size: 0,
        }
    }

    pub fn last_size(&self) -> usize {
        self.last_size
    }

    // read_until preserves partially read bytes in line across select! branches.
    pub async fn read<T: DeserializeOwned>(&mut self) -> Result<T, ClientError> {
        let remaining = MAX_FRAME + 1 - self.line.len();
        (&mut self.input)
            .take(remaining as u64)
            .read_until(b'\n', &mut self.line)
            .await
            .map_err(|error| ClientError::Transport(error.to_string()))?;
        if self.line.len() > MAX_FRAME {
            return Err(ClientError::FrameTooLarge);
        }
        if self.line.is_empty() {
            return Err(ClientError::Transport("worker closed stdout".into()));
        }
        if self.line.last() != Some(&b'\n') {
            return Err(ClientError::Protocol("unterminated frame".into()));
        }
        if self.line.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
            return Err(ClientError::Protocol("expected a JSON object".into()));
        }
        let message = serde_json::from_slice(&self.line)
            .map_err(|error| ClientError::Protocol(error.to_string()));
        self.last_size = self.line.len();
        self.line.clear();
        message
    }
}

pub(crate) struct Frame {
    pub bytes: Vec<u8>,
    _budget: OwnedSemaphorePermit,
}

impl Frame {
    pub fn rpc_reply(
        id: u64,
        generation: Option<u64>,
        result: Result<Value, String>,
        budget: &Arc<Semaphore>,
    ) -> Result<Self, ClientError> {
        let reply = match &result {
            Ok(value) => Reply::Value { value },
            Err(error) => Reply::Error { error },
        };
        Self::encode(&Outgoing::RpcResult { id, reply }, generation, budget)
            .or_else(|error| {
                // An action can already have taken effect even if its value
                // will not fit in a response frame.
                let reason = format!("cannot return worker RPC outcome: {error}");
                let reply = Reply::Error { error: &reason };
                Self::encode(&Outgoing::RpcResult { id, reply }, generation, budget)
            })
            .map_err(|error| ClientError::Transport(format!("cannot queue RPC reply: {error}")))
    }

    pub fn encode(
        message: &Outgoing<'_>,
        generation: Option<u64>,
        budget: &Arc<Semaphore>,
    ) -> Result<Self, ClientError> {
        let bytes = Self::serialize(message, generation)?;
        let permit = budget
            .clone()
            .try_acquire_many_owned(bytes.len() as u32)
            .map_err(|_| ClientError::Busy)?;
        Ok(Self {
            bytes,
            _budget: permit,
        })
    }

    /// Reserve before allocating the buffer. Waiting large events cannot pile
    /// up additional serialized copies outside the byte budget.
    pub async fn queued(
        message: &Outgoing<'_>,
        generation: Option<u64>,
        budget: &Arc<Semaphore>,
    ) -> Result<Self, ClientError> {
        let mut reserve = budget
            .clone()
            .acquire_many_owned(MAX_FRAME as u32)
            .await
            .map_err(|_| ClientError::Closed)?;
        let bytes = Self::serialize(message, generation)?;
        let permit = reserve
            .split(bytes.len())
            .expect("frame fits reserved space");
        Ok(Self {
            bytes,
            _budget: permit,
        })
    }

    fn serialize(message: &Outgoing<'_>, generation: Option<u64>) -> Result<Vec<u8>, ClientError> {
        #[derive(Serialize)]
        struct Envelope<'a, 'b> {
            #[serde(flatten)]
            message: &'a Outgoing<'b>,
            #[serde(skip_serializing_if = "Option::is_none")]
            generation: Option<u64>,
        }
        let mut buffer = LimitedBuffer(Vec::new());
        serde_json::to_writer(
            &mut buffer,
            &Envelope {
                message,
                generation,
            },
        )
        .map_err(|error| {
            if error.is_io() {
                ClientError::FrameTooLarge
            } else {
                ClientError::Protocol(error.to_string())
            }
        })?;
        buffer.0.push(b'\n');
        Ok(buffer.0)
    }
}

struct LimitedBuffer(Vec<u8>);

impl Write for LimitedBuffer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > MAX_FRAME - 1 - self.0.len() {
            return Err(io::Error::other("frame too large"));
        }
        self.0.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
