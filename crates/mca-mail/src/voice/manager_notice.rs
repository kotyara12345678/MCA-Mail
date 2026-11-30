//! Manager notification for a voice lead.
//!
//! The email channel queues a manager card from `orchestration::manager_card`
//! when a lead is qualified. A voice lead never gets there (it has no inbound
//! email to orchestrate), so this module does the same job for the phone
//! channel: render the lead the call left behind and push one copy per
//! configured manager into the shared outbox.
//!
//! Delivery stays where it is for every other message: the outbox worker is
//! the only component that talks SMTP, and `SEND_MANAGER_CARD` can hold these
//! rows without touching the customer-reply path. Queuing is therefore cheap
//! and always auditable; a skip (no recipient, no config) is simply no row.

use chrono::Utc;
use sqlx::PgPool;
use tracing::info;
use uuid::Uuid;

use crate::config::AppConfig;
use crate::domain::{LeadId, ManagerCard, RequirementField};
use crate::error::AppError;
use crate::persistence::{
    lead_repo,
    outbox_repo::{self, OutboundIntent, OutboundKind},
    requirement_repo, voice_repo,
};

/// Idempotency key for one voice lead's card to one address.
///
/// The lead, not the call, is the unit: a subscriber who calls twice must not
/// flood the managers with two identical cards, and a replayed finish-call
/// must collapse onto the row that already carries it.
pub fn notice_key(lead_id: LeadId, recipient: &str) -> String {
    format!(
        "voice_lead:{lead_id}:{}",
        recipient.trim().to_ascii_lowercase()
    )
}

/// Queue the manager card for a voice lead, once per recipient.
///
/// Returns how many rows were actually created (0 when the recipient list is
/// empty or every row already exists). Nothing here fails a call: the caller
/// logs a queue error and the transcript is already stored.
pub async fn enqueue(
    pool: &PgPool,
    config: Option<&AppConfig>,
    lead_id: LeadId,
) -> Result<usize, AppError> {
    let Some(config) = config else {
        return Ok(0);
    };
    let recipients = config.security.manager_card.recipients();
    if recipients.is_empty() {
        info!(%lead_id, "voice manager card skipped: no recipient configured");
        return Ok(0);
    }

    let lead = lead_repo::get(pool, lead_id).await?;
    let requirements = requirement_repo::all(pool, lead_id).await?;
    let history = voice_repo::conversation(pool, lead_id).await?;

    let card = ManagerCard {
        lead: &lead,
        requirements: &requirements,
        history: &history,
        generated_at: Utc::now(),
    };
    let body_text = card.to_text();
    let body_html = card.to_html();

    let phone = lead
        .callback_phone
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(lead.contact_email.as_str());
    let goods = requirements
        .iter()
        .find(|r| r.field == RequirementField::GoodsName)
        .and_then(|r| r.value.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("груз не указан");
    let subject = format!("Лид с телефона {phone}: {goods}");

    let mut queued = 0usize;
    for recipient in recipients {
        let intent = OutboundIntent {
            message_type: OutboundKind::ManagerCard,
            lead_id: Some(lead_id),
            email_id: lead.primary_email_id,
            run_id: None,
            recipient: recipient.to_string(),
            subject: subject.clone(),
            body_text: body_text.clone(),
            body_html: body_html.clone(),
            in_reply_to: None,
            ref_headers: Vec::new(),
            idempotency_key: notice_key(lead_id, recipient),
            correlation_id: None,
        };
        match outbox_repo::enqueue_send(pool, &intent).await? {
            Some(outbox_id) => {
                queued += 1;
                info!(
                    outbox_id = %outbox_id,
                    %lead_id,
                    recipient,
                    "voice manager card queued"
                );
            }
            None => info!(
                %lead_id,
                recipient,
                "voice manager card already queued for this lead"
            ),
        }
    }
    Ok(queued)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_is_per_lead_and_recipient() {
        let id = Uuid::nil();
        assert_eq!(
            notice_key(id, "Parkin@MCA-log.com"),
            notice_key(id, "parkin@mca-log.com")
        );
        assert_ne!(
            notice_key(id, "a@mca-log.com"),
            notice_key(id, "b@mca-log.com")
        );
    }
}
