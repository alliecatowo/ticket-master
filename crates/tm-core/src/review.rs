//! Review data correlated to one submission in the ordered ticket history.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use tm_events::Event;
use tm_types::{ArtifactId, TicketId};

use crate::{Evidence, EvidenceKind};

/// The latest reviewable or decided submission from a contiguous event prefix.
#[derive(Debug, Serialize)]
pub struct Submission {
    /// Sequence of the submission event, used to guard a subsequent decision.
    pub seq: u64,
    /// The summary recorded with this submission.
    pub summary: String,
    /// Evidence linked by the submission itself.
    pub evidence: Vec<Evidence>,
}

#[derive(Deserialize)]
struct EvidenceLink {
    kind: EvidenceKind,
    artifact: ArtifactId,
    summary: String,
}

impl Submission {
    /// Find the latest submission in an ascending event prefix. Store::submit appends its
    /// review links directly after the submission within the same transaction. Later links do
    /// not record a submission identity, so leave those in the ticket-wide evidence history.
    pub fn latest(events: &[Event], ticket: &TicketId) -> tm_types::Result<Option<Self>> {
        let Some((index, submitted)) =
            events.iter().enumerate().rev().find_map(|(index, event)| {
                event
                    .payload
                    .as_ticket_submitted()
                    .filter(|submission| &submission.ticket == ticket)
                    .map(|submission| (index, submission))
            })
        else {
            return Ok(None);
        };

        let submitted_event = &events[index];
        let mut evidence = BTreeMap::new();
        for event in &events[index + 1..] {
            let Some(link) = event
                .payload
                .as_ticket_updated()
                .filter(|update| &update.ticket == ticket && event.actor == submitted_event.actor)
                .and_then(|update| update.fields.get("evidence_attached"))
            else {
                break;
            };
            let link: EvidenceLink = serde_json::from_value(link.clone())?;
            if link.kind != EvidenceKind::Review || link.summary != "submission evidence" {
                break;
            }
            evidence.insert(
                link.artifact.clone(),
                Evidence {
                    ticket: ticket.clone(),
                    kind: link.kind,
                    artifact: link.artifact,
                    produced_by: event.actor.clone(),
                    ts: event.ts,
                    summary: link.summary,
                },
            );
        }
        Ok(Some(Self {
            seq: submitted_event.seq,
            summary: submitted.summary.clone(),
            evidence: evidence.into_values().collect(),
        }))
    }
}
