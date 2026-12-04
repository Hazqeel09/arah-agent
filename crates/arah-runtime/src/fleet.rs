//! Multi-harness fleet registry (`StructuredAgentDefinition`, Orca-inspired).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredAgentDefinition {
    pub id: String,
    pub harness_kind: String,
    pub command: Vec<String>,
    pub capabilities: Vec<String>,
    pub supports_headless: bool,
}

#[derive(Debug, Default)]
pub struct FleetRegistry {
    agents: BTreeMap<String, StructuredAgentDefinition>,
}

impl FleetRegistry {
    pub fn with_defaults() -> Self {
        let mut reg = Self::default();
        for def in [
            StructuredAgentDefinition {
                id: "arah-agent".into(),
                harness_kind: "arah-agent".into(),
                command: vec!["arah-agent".into(), "run".into()],
                capabilities: vec![
                    "arah".into(),
                    "demotic".into(),
                    "tape".into(),
                    "lean4".into(),
                ],
                supports_headless: true,
            },
            StructuredAgentDefinition {
                id: "claude".into(),
                harness_kind: "claude-code".into(),
                command: vec!["claude".into(), "-p".into()],
                capabilities: vec!["coding".into(), "review".into()],
                supports_headless: true,
            },
            StructuredAgentDefinition {
                id: "codex".into(),
                harness_kind: "codex".into(),
                command: vec!["codex".into(), "exec".into()],
                capabilities: vec!["coding".into(), "refactor".into()],
                supports_headless: true,
            },
            StructuredAgentDefinition {
                id: "omp".into(),
                harness_kind: "oh-my-pi".into(),
                command: vec!["omp".into(), "-p".into()],
                capabilities: vec!["coding".into(), "hashline".into()],
                supports_headless: true,
            },
        ] {
            reg.register(def);
        }
        reg
    }

    pub fn register(&mut self, def: StructuredAgentDefinition) {
        self.agents.insert(def.id.clone(), def);
    }

    pub fn get(&self, id: &str) -> Option<&StructuredAgentDefinition> {
        self.agents.get(id)
    }

    pub fn list(&self) -> Vec<StructuredAgentDefinition> {
        self.agents.values().cloned().collect()
    }
}
