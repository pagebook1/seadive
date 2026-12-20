mod agent;
pub mod claude;

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use updraft_protocol::Command;

pub use agent::{workbench_request, Agent};

/// A captured screenshot frame in screenshot pixel coordinates.
#[derive(Debug, Clone)]
pub struct Frame {
    pub image: Vec<u8>,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
    pub ui: Option<String>,
}

#[async_trait]
pub trait Screen: Send + Sync {
    async fn capture(&self) -> anyhow::Result<Frame>;

    async fn settle(&self, max: Duration) {
        tokio::time::sleep(max.min(Duration::from_millis(350))).await;
    }
}

#[async_trait]
pub trait Executor: Send + Sync {
    async fn run(&self, cmd: &Command, frame: &Frame) -> anyhow::Result<()>;
}

#[async_trait]
pub trait Gate: Send + Sync {
    async fn confirm(&self, cmd: &Command, reason: &str) -> bool;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    pub model: String,
    pub max_turns: u32,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            model: "claude-sonnet-5-5".to_string(),
            max_turns: 25,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum StepStatus {
    About,
    Done,
    Skipped(String),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum AgentEvent {
    Started {
        task: String,
    },
    Thinking {
        turn: u32,
    },
    Step {
        n: u32,
        cmd: Command,
        status: StepStatus,
    },
    Said(String),
    Revised(String),
    Clarifying(String),
    Asked(String),
    Finished {
        summary: String,
    },
    Failed {
        error: String,
    },
    Stopped,
}
