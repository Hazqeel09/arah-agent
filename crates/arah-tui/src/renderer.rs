//! Zero-block 2-phase dirty `NonBlockingRenderer` with Elastic Speculative Slots
//! (`Active -> Settled -> Committed`) and DEC 2026 synchronized update framing.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const DEC_2026_BEGIN: &str = "\x1b[?2026h";
pub const DEC_2026_END: &str = "\x1b[?2026l";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotState {
    Active,
    Settled,
    Committed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeculativeSlot {
    pub slot_id: String,
    pub label: String,
    pub content: String,
    pub state: SlotState,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirtyFlags {
    pub header: bool,
    pub transcript: bool,
    pub slots: bool,
    pub inspector: bool,
}

impl DirtyFlags {
    pub fn all() -> Self {
        Self {
            header: true,
            transcript: true,
            slots: true,
            inspector: true,
        }
    }

    pub fn any(self) -> bool {
        self.header || self.transcript || self.slots || self.inspector
    }
}

/// Pure, allocation-light 2-phase terminal frame renderer.
/// Never awaits network, disk sync, or background telemetry on the paint path.
#[derive(Debug)]
pub struct NonBlockingRenderer {
    title: String,
    status_line: String,
    committed_lines: Vec<String>,
    slots: BTreeMap<String, SpeculativeSlot>,
    inspector_visible: bool,
    inspector_lines: Vec<String>,
    dirty: DirtyFlags,
    frame_seq: u64,
    last_frame: String,
}

impl NonBlockingRenderer {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            status_line: "ready".to_string(),
            committed_lines: Vec::new(),
            slots: BTreeMap::new(),
            inspector_visible: false,
            inspector_lines: Vec::new(),
            dirty: DirtyFlags::all(),
            frame_seq: 0,
            last_frame: String::new(),
        }
    }

    pub fn set_status(&mut self, status: impl Into<String>) {
        self.status_line = status.into();
        self.dirty.header = true;
    }

    pub fn push_line(&mut self, line: impl Into<String>) {
        self.committed_lines.push(line.into());
        self.dirty.transcript = true;
    }

    pub fn upsert_slot(
        &mut self,
        slot_id: impl Into<String>,
        label: impl Into<String>,
        content: impl Into<String>,
    ) {
        let id = slot_id.into();
        self.slots.insert(
            id.clone(),
            SpeculativeSlot {
                slot_id: id,
                label: label.into(),
                content: content.into(),
                state: SlotState::Active,
            },
        );
        self.dirty.slots = true;
    }

    pub fn settle_slot(&mut self, slot_id: &str, final_content: impl Into<String>) {
        if let Some(slot) = self.slots.get_mut(slot_id) {
            slot.content = final_content.into();
            slot.state = SlotState::Settled;
            self.dirty.slots = true;
        }
    }

    /// Commits all `Settled` elastic slots cleanly into immutable inline scrollback.
    pub fn commit_settled_slots(&mut self) -> usize {
        let settled_ids: Vec<String> = self
            .slots
            .values()
            .filter(|s| s.state == SlotState::Settled)
            .map(|s| s.slot_id.clone())
            .collect();
        let count = settled_ids.len();
        for id in settled_ids {
            if let Some(mut slot) = self.slots.remove(&id) {
                slot.state = SlotState::Committed;
                self.committed_lines
                    .push(format!("[{}] {}", slot.label, slot.content));
            }
        }
        if count > 0 {
            self.dirty.transcript = true;
            self.dirty.slots = true;
        }
        count
    }

    pub fn toggle_inspector(&mut self) {
        self.inspector_visible = !self.inspector_visible;
        self.dirty.inspector = true;
    }

    pub fn set_inspector_lines(&mut self, lines: Vec<String>) {
        self.inspector_lines = lines;
        self.dirty.inspector = true;
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty.any()
    }

    pub fn frame_seq(&self) -> u64 {
        self.frame_seq
    }

    /// Phase 2: Renders a deterministic DEC 2026 synchronized frame only if dirty.
    /// Returns `None` when clean (zero redundant repaints!).
    pub fn render_if_dirty(&mut self) -> Option<String> {
        if !self.dirty.any() {
            return None;
        }
        let mut body = String::with_capacity(512);
        body.push_str(DEC_2026_BEGIN);
        body.push_str(&format!("=== {} | {} ===\n", self.title, self.status_line));
        for line in &self.committed_lines {
            body.push_str(line);
            body.push('\n');
        }
        for slot in self.slots.values() {
            let badge = match slot.state {
                SlotState::Active => "ACTIVE",
                SlotState::Settled => "SETTLED",
                SlotState::Committed => "COMMITTED",
            };
            body.push_str(&format!("  [{badge}:{}] {}\n", slot.label, slot.content));
        }
        if self.inspector_visible {
            body.push_str("--- Inspector ---\n");
            for line in &self.inspector_lines {
                body.push_str("  ");
                body.push_str(line);
                body.push('\n');
            }
        }
        body.push_str(DEC_2026_END);

        self.dirty = DirtyFlags::default();
        self.frame_seq += 1;
        self.last_frame = body.clone();
        Some(body)
    }
}
