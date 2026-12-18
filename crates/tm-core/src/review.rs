//! Review data correlated to one submission in the ordered ticket history.

use std::collections::BTreeSet;

use serde::Serialize;
use tm_events::Event;
use tm_types::TicketId;

use crate::{Evidence, EvidenceKind};

pub(crate) const SUBMISSION_EVIDENCE_SUMMARY: &str = "submission evidence";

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

impl Submission {
    /// Find the latest submission in an ascending event prefix. Only the submission event's
    /// explicit artifact list identifies what was submitted. Older events still give the summary,
    /// and their attachments remain in the ticket-wide evidence history.
    pub fn latest(events: &[Event], ticket: &TicketId) -> Option<Self> {
        let (event, submitted) = events.iter().rev().find_map(|event| {
            event
                .payload
                .as_ticket_submitted()
                .filter(|submission| &submission.ticket == ticket)
                .map(|submission| (event, submission))
        })?;
        let evidence = submitted
            .evidence
            .iter()
            .flatten()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|artifact| Evidence {
                ticket: ticket.clone(),
                kind: EvidenceKind::Review,
                artifact: artifact.clone(),
                produced_by: event.actor.clone(),
                ts: event.ts,
                summary: SUBMISSION_EVIDENCE_SUMMARY.to_string(),
            })
            .collect();
        Some(Self {
            seq: event.seq,
            summary: submitted.summary.clone(),
            evidence,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tm_events::{EventDraft, EventKind, EventLog, Payload};
    use tm_types::ParticipantId;

    use super::*;

    #[test]
    fn legacy_submission_round_trips_without_claiming_ambiguous_evidence() {
        let dir = tempfile::tempdir().expect("fixture");
        let log = EventLog::open(&dir.path().join("project.db")).expect("event log");
        let ticket = TicketId::new("T-1").expect("ticket ID");
        let actor = ParticipantId::system();
        let old_json = json!({"ticket": ticket, "summary": "historical summary"});
        let payload = Payload::from_json(EventKind::TicketSubmitted, old_json.clone())
            .expect("decode legacy payload");
        assert_eq!(payload.to_json().expect("encode legacy payload"), old_json);

        let submitted = log
            .append(EventDraft::new(
                actor.clone(),
                ticket.clone().into(),
                payload,
            ))
            .expect("append historical submission");
        let linked = Payload::from_json(
            EventKind::TicketUpdated,
            json!({
                "ticket": ticket,
                "fields": {"evidence_attached": {
                    "kind": "review",
                    "artifact": "ART-000000000001",
                    "summary": SUBMISSION_EVIDENCE_SUMMARY,
                }},
            }),
        )
        .expect("legacy evidence link");
        log.append(EventDraft::new(actor, ticket.clone().into(), linked))
            .expect("append an indistinguishable adjacent link");

        let events = log.read_from(1, 2).expect("read historical events");
        let review = Submission::latest(&events, &ticket).expect("historical summary");
        assert_eq!(review.seq, submitted.seq);
        assert_eq!(review.summary, "historical summary");
        assert!(review.evidence.is_empty());
        assert!(log.verify_chain().expect("event chain").is_valid());
    }
}
