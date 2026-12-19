//! Arm-agnostic, non-overfit mock provider and evidence payload types for #68.
//!
//! [`QueryBasedMockProvider`] receives ONLY query schemas (`path`, `symbol`, `require_live_hash`)
//! — zero ground-truth values — and inspects ONLY the serialized `CompletionRequest`. It reports
//! `Duration::ZERO` latency so offline timing reflects real execution without simulated delays.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tm_context::command::{
    CommandCache, CommandExecutor, CommandResult, CommandSpec, ExecutionOutcome,
};
use tm_provider::{
    Candidate, Completion, CompletionRequest, ContentBlock, ModelId, Provider, ProviderError,
    StopReason, Usage,
};
use tm_types::{ArtifactId, Clock, Result as TmResult, TicketId, Timestamp, TmError};

pub struct NullCmd;

impl CommandCache for NullCmd {
    fn get(&self, _: &str) -> TmResult<Option<CommandResult>> {
        Ok(None)
    }
    fn put(
        &self,
        _: &str,
        _: &[String],
        _: i32,
        _: Timestamp,
        _: Timestamp,
        _: &[u8],
        _: &[u8],
    ) -> TmResult<CommandResult> {
        Err(TmError::Invariant("shell disabled".into()))
    }
    fn read_artifact(&self, id: &ArtifactId) -> TmResult<Vec<u8>> {
        Err(TmError::not_found("artifact", id.as_str()))
    }
}

impl CommandExecutor for NullCmd {
    fn execute(&self, _: &CommandSpec) -> TmResult<ExecutionOutcome> {
        Err(TmError::Invariant("shell disabled".into()))
    }
}

/// Query passed to [`QueryBasedMockProvider`] — deliberately carries NO expected answers.
#[derive(Debug, Clone)]
pub struct QueryTarget {
    pub path: String,
    pub symbol: String,
    pub require_live_hash: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SubmittedFact {
    pub path: String,
    pub symbol: String,
    pub value: u64,
    pub live_hash: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct EvidenceReport {
    pub case_id: String,
    pub facts: Vec<SubmittedFact>,
    pub dependency_summary: Option<String>,
    pub decision_summary: Option<String>,
}

/// Generic integer extractor for `const SYMBOL: <ty> = <num>;` and `symbol=<num>` — no answers.
pub fn extract_symbol_values(text: &str, symbol: &str) -> BTreeSet<u64> {
    let mut vals = BTreeSet::new();
    let const_pat = format!("const {symbol}");
    let kv_pat = format!("{}=", symbol.to_ascii_lowercase());
    let parse_u64 = |s: &str| {
        let d: String = s
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '_')
            .filter(|c| *c != '_')
            .collect();
        (!d.is_empty()).then(|| d.parse::<u64>().ok()).flatten()
    };

    for line in text.lines() {
        if let Some(v) = line
            .find(&const_pat)
            .and_then(|p| line[p + const_pat.len()..].split_once('='))
            .and_then(|(_, rhs)| parse_u64(rhs))
        {
            vals.insert(v);
        }
        let lower = line.to_ascii_lowercase();
        let mut pos = 0;
        while let Some(rel) = lower[pos..].find(&kv_pat) {
            let idx = pos + rel;
            let boundary = idx == 0
                || (!lower.as_bytes()[idx - 1].is_ascii_alphanumeric()
                    && lower.as_bytes()[idx - 1] != b'_');
            if boundary {
                if let Some(v) = parse_u64(&lower[idx + kv_pat.len()..]) {
                    vals.insert(v);
                }
            }
            pos = idx + kv_pat.len();
        }
    }
    vals
}

pub struct QueryBasedMockProvider {
    pub model: ModelId,
    pub clock: Arc<dyn Clock>,
    pub case_id: &'static str,
    pub targets: Vec<QueryTarget>,
    pub dep_ticket: Option<TicketId>,
    pub decision_subject: Option<&'static str>,
    pub request_bytes: Mutex<Vec<usize>>,
}

impl QueryBasedMockProvider {
    fn block_bytes(b: &ContentBlock) -> usize {
        match b {
            ContentBlock::Text { text } => text.len(),
            ContentBlock::ToolUse { name, input, .. } => name.len() + input.to_string().len(),
            ContentBlock::ToolResult { content, .. } => content.iter().map(Self::block_bytes).sum(),
        }
    }

    fn extract_dep(prompt: &str, tickets: &BTreeMap<String, String>, id: &str) -> Option<String> {
        prompt
            .find(&format!("**{id}**:"))
            .map(|p| {
                prompt[p..]
                    .lines()
                    .take_while(|l| !l.trim().is_empty() && !l.starts_with("## "))
                    .collect::<Vec<_>>()
                    .join(" | ")
            })
            .or_else(|| tickets.get(id).cloned())
    }

    fn extract_decision(
        prompt: &str,
        reads: &BTreeMap<String, (String, String)>,
        subj: &str,
    ) -> Option<String> {
        let prefix = format!("{subj}: ");
        prompt
            .lines()
            .find(|l| l.trim_start().starts_with(&prefix))
            .map(|l| l.trim().into())
            .or_else(|| {
                reads.values().find_map(|(c, _)| {
                    c.lines()
                        .find(|l| l.to_ascii_lowercase().contains("decision:"))
                        .map(|l| l.trim().into())
                })
            })
    }

    fn next_tool_call(&self, req: &CompletionRequest, idx: usize) -> ContentBlock {
        let (mut prompt, mut live_reads, mut tickets, mut artifact) =
            (String::new(), BTreeMap::new(), BTreeMap::new(), None);
        for block in req.messages.iter().flat_map(|m| &m.content) {
            match block {
                ContentBlock::Text { text } => {
                    prompt.push_str(text);
                    prompt.push('\n');
                }
                ContentBlock::ToolResult {
                    content,
                    is_error: false,
                    ..
                } => {
                    for inner in content {
                        let ContentBlock::Text { text } = inner else {
                            continue;
                        };
                        let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
                            continue;
                        };
                        if let Some(a) = v["artifact"].as_str() {
                            artifact = Some(a.to_string());
                        }
                        if let (Some(p), Some(c), Some(h)) = (
                            v["path"].as_str(),
                            v["content"].as_str(),
                            v["hash"].as_str(),
                        ) {
                            live_reads.insert(p.to_string(), (c.to_string(), h.to_string()));
                        }
                        if let (Some(id), Some(obj)) = (v["id"].as_str(), v["objective"].as_str()) {
                            tickets.insert(id.to_string(), obj.to_string());
                        }
                    }
                }
                _ => {}
            }
        }

        if let Some(art) = artifact {
            return ContentBlock::ToolUse {
                id: "call-submit".into(),
                name: "ticket.submit".into(),
                input: serde_json::json!({ "summary": format!("verified {}", self.case_id), "evidence": [art] }),
            };
        }
        if let Some(dep) = self
            .dep_ticket
            .as_ref()
            .filter(|id| Self::extract_dep(&prompt, &tickets, id.as_str()).is_none())
        {
            return ContentBlock::ToolUse {
                id: format!("call-ticket-{idx}"),
                name: "ticket.get".into(),
                input: serde_json::json!({ "ticket": dep.as_str() }),
            };
        }
        if let Some(path) = self.targets.iter().find_map(|t| {
            if live_reads.contains_key(&t.path) {
                return None;
            }
            // Read live when a live hash is required, the path is missing, or visible values conflict.
            (t.require_live_hash
                || !prompt.contains(&t.path)
                || extract_symbol_values(&prompt, &t.symbol).len() != 1)
                .then_some(t.path.as_str())
        }) {
            return ContentBlock::ToolUse {
                id: format!("call-read-{idx}"),
                name: "fs.read".into(),
                input: serde_json::json!({ "path": path }),
            };
        }

        let report = EvidenceReport {
            case_id: self.case_id.into(),
            facts: self
                .targets
                .iter()
                .map(|t| {
                    let (src, live_hash) = live_reads
                        .get(&t.path)
                        .map(|(c, h)| (c.as_str(), Some(h.clone())))
                        .unwrap_or((prompt.as_str(), None));
                    SubmittedFact {
                        path: t.path.clone(),
                        symbol: t.symbol.clone(),
                        value: extract_symbol_values(src, &t.symbol)
                            .into_iter()
                            .next()
                            .expect("resolved value"),
                        live_hash,
                    }
                })
                .collect(),
            dependency_summary: self
                .dep_ticket
                .as_ref()
                .and_then(|id| Self::extract_dep(&prompt, &tickets, id.as_str())),
            decision_summary: self
                .decision_subject
                .and_then(|s| Self::extract_decision(&prompt, &live_reads, s)),
        };
        ContentBlock::ToolUse {
            id: "call-store".into(),
            name: "artifact.store".into(),
            input: serde_json::json!({
                "kind": "report",
                "media_type": "application/json",
                "content": serde_json::to_string(&report).expect("encode report"),
            }),
        }
    }
}

#[async_trait::async_trait]
impl Provider for QueryBasedMockProvider {
    fn id(&self) -> &str {
        "mock"
    }

    async fn complete(&self, req: CompletionRequest) -> Result<Completion, ProviderError> {
        let req_bytes = req.system.as_ref().map_or(0, String::len)
            + req
                .messages
                .iter()
                .flat_map(|m| &m.content)
                .map(Self::block_bytes)
                .sum::<usize>();
        let idx = {
            let mut log = self.request_bytes.lock().expect("lock");
            log.push(req_bytes);
            log.len()
        };
        Ok(Completion {
            model: req.model_or(&self.model),
            candidates: vec![Candidate {
                content: vec![self.next_tool_call(&req, idx)],
                stop_reason: StopReason::ToolUse,
            }],
            usage: Usage {
                input_tokens: req_bytes.div_ceil(4) as u32,
                output_tokens: 24,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            },
            latency: Duration::ZERO,
            received_at: self.clock.now(),
        })
    }

    async fn embed(
        &self,
        _: tm_provider::EmbedRequest,
    ) -> Result<tm_provider::Embeddings, ProviderError> {
        Err(ProviderError::MalformedResponse(
            "embeddings disabled".into(),
        ))
    }
}
