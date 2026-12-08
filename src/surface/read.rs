// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 Sylvode LLC

//! Native surface reads and conversation-scoped terminal sessions.

use ramflux_protocol::{SurfaceSnapshot, SurfaceState, canonical_json_bytes};
use serde_json::{Value, json};
use std::collections::BTreeMap;

use crate::i18n::{self, Arg, Key, Locale};
use crate::{TuiApp, TuiBus, TuiError};

#[derive(Clone, Debug, Default)]
pub(crate) struct Cards {
    pub rows: Vec<Card>,
    pub selected: usize,
    pub open: bool,
    pub control: usize,
    pub editing: Option<String>,
    pub notice: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct Card {
    pub(super) reference: String,
    pub(super) conversation: String,
    pub(super) author: String,
    pub(super) fallback: String,
    pub(super) state: Option<SurfaceState>,
    pub(super) unavailable: Option<String>,
    pub(super) drafts: BTreeMap<String, Value>,
    pub(super) result: Option<String>,
}

pub(crate) fn invalid(locale: Locale, message: impl Into<String>) -> TuiError {
    let detail = message.into();
    TuiError::ReadModel(i18n::say(
        locale,
        Key::CardPrefixed,
        &[("detail", Arg::Text(detail.as_str()))],
    ))
}

pub(crate) fn protocol(locale: Locale, error: impl std::fmt::Display) -> TuiError {
    invalid(locale, error.to_string())
}

pub(crate) fn string<'a>(locale: Locale, value: &'a Value, key: &str) -> Result<&'a str, TuiError> {
    value.get(key).and_then(Value::as_str).ok_or_else(|| {
        invalid(locale, i18n::say(locale, Key::SurfaceMissing, &[("key", Arg::Text(key))]))
    })
}

pub(super) fn phrase(locale: Locale, key: Key) -> String {
    i18n::text(locale, key).to_owned()
}

impl Card {
    pub(super) fn parse(
        locale: Locale,
        value: &Value,
        conversation: &str,
        reference: &str,
    ) -> Result<Self, TuiError> {
        if string(locale, value, "conversation_id")? != conversation
            || string(locale, value, "surface_ref")? != reference
        {
            return Err(invalid(locale, phrase(locale, Key::SurfaceScopeMismatch)));
        }
        let mut card = Self {
            reference: reference.into(),
            conversation: conversation.into(),
            author: string(locale, value, "author_principal_id")?.into(),
            fallback: value
                .get("fallback_text")
                .and_then(Value::as_str)
                .unwrap_or(i18n::text(locale, Key::CardUnavailable))
                .into(),
            state: None,
            unavailable: None,
            drafts: BTreeMap::new(),
            result: None,
        };
        // A locally authored snapshot may be readable for planning without renderer authority.
        if value.get("render_allowed").and_then(Value::as_bool) != Some(true) {
            card.unavailable = Some(phrase(locale, Key::TextFallback));
            return Ok(card);
        }
        if value.get("snapshot").is_none_or(Value::is_null) {
            card.unavailable = Some(phrase(locale, Key::CardContentUnavailable));
            return Ok(card);
        }
        let snapshot: SurfaceSnapshot = serde_json::from_value(
            value
                .get("snapshot")
                .cloned()
                .ok_or_else(|| invalid(locale, phrase(locale, Key::MissingSnapshot)))?,
        )?;
        card.fallback.clone_from(&snapshot.fallback_text);
        if snapshot.surface_id != string(locale, value, "surface_id")? {
            return Err(invalid(locale, phrase(locale, Key::SnapshotIdentity)));
        }
        let mut checkpoint = serde_json::to_value(&snapshot)?;
        checkpoint
            .as_object_mut()
            .ok_or_else(|| invalid(locale, phrase(locale, Key::InvalidSnapshot)))?
            .extend([
                ("conversationId".into(), json!(conversation)),
                (
                    "surfaceVersion".into(),
                    value
                        .get("version")
                        .cloned()
                        .ok_or_else(|| invalid(locale, phrase(locale, Key::MissingVersion)))?,
                ),
            ]);
        let state = SurfaceState::from_checkpoint_bytes(
            &canonical_json_bytes(&checkpoint).map_err(|error| protocol(locale, error))?,
        )
        .map_err(|error| protocol(locale, error))?;
        if state.hash() != value.get("surface_hash").and_then(Value::as_str) {
            return Err(invalid(locale, phrase(locale, Key::SnapshotHash)));
        }
        if state.is_closed() || value.get("closed").and_then(Value::as_bool) != Some(false) {
            card.unavailable = Some(phrase(locale, Key::CardClosed));
        } else if value.get("out_of_sync").and_then(Value::as_bool) != Some(false) {
            card.unavailable = Some(phrase(locale, Key::CardOutOfSync));
        }
        card.result =
            value.get("actions").and_then(Value::as_array).and_then(|actions| actions.last()).map(
                |action| {
                    if action.get("receipt_verified").and_then(Value::as_bool) == Some(true) {
                        phrase(locale, Key::ReceiptVerified)
                    } else {
                        phrase(locale, Key::ReceiptPending)
                    }
                },
            );
        card.state = Some(state);
        Ok(card)
    }

    pub(super) fn same_revision(&self, other: &Self) -> bool {
        self.reference == other.reference
            && self.author == other.author
            && self.conversation == other.conversation
            && self.unavailable == other.unavailable
            && self.state.as_ref().map(|s| (s.version(), s.hash()))
                == other.state.as_ref().map(|s| (s.version(), s.hash()))
    }
}

impl TuiApp {
    pub(crate) async fn refresh_cards<B: TuiBus + Send>(
        &mut self,
        bus: &mut B,
    ) -> Result<(), TuiError> {
        let conversation = self
            .state
            .conversations
            .get(self.state.selected_conversation)
            .map(|row| row.id.clone());
        let Some(conversation) = conversation else {
            self.cards = Cards::default();
            return Ok(());
        };
        // Clear first: a failed read must never leave another conversation's controls active.
        let previous = std::mem::take(&mut self.cards);
        let result = self.read_cards(bus, &conversation).await;
        match result {
            Ok(mut cards) => {
                let selected_ref =
                    previous.rows.get(previous.selected).map(|c| c.reference.as_str());
                for card in &mut cards.rows {
                    if let Some(old) = previous.rows.iter().find(|old| old.same_revision(card)) {
                        card.drafts.clone_from(&old.drafts);
                        if card.result.is_none() {
                            card.result.clone_from(&old.result);
                        }
                    }
                }
                cards.selected = cards
                    .rows
                    .iter()
                    .position(|c| Some(c.reference.as_str()) == selected_ref)
                    .unwrap_or(0);
                cards.open = previous.open && !cards.rows.is_empty();
                cards.control = previous.control;
                // A changed revision discards edits, even while a field is being entered.
                if cards
                    .rows
                    .get(cards.selected)
                    .zip(previous.rows.get(previous.selected))
                    .is_some_and(|(a, b)| a.same_revision(b))
                {
                    cards.editing = previous.editing;
                }
                self.cards = cards;
                Ok(())
            }
            Err(error) => {
                self.cards.notice = Some(phrase(self.state.locale, Key::CardsLoadFailed));
                Err(error)
            }
        }
    }

    async fn read_cards<B: TuiBus + Send>(
        &self,
        bus: &mut B,
        conversation: &str,
    ) -> Result<Cards, TuiError> {
        let mut cards = Cards::default();
        let locale = self.state.locale;
        let mut cursor = Value::Null;
        // At most 100 explicit content reads; pagination never makes an unbounded loop.
        for _ in 0..10 {
            let page = bus
                .request(
                    Some(self.state.account_id.clone()),
                    "surface",
                    "surface.list",
                    json!({"conversation_id":conversation,"cursor":cursor,"limit":10}),
                )
                .await?;
            let rows = page
                .get("surfaces")
                .and_then(Value::as_array)
                .ok_or_else(|| invalid(locale, phrase(locale, Key::InvalidSurfaceList)))?;
            if rows.len() > 10 {
                return Err(invalid(locale, phrase(locale, Key::SurfacePageTooLarge)));
            }
            for row in rows {
                let reference = string(locale, row, "surface_ref")?;
                if cards.rows.iter().any(|card| card.reference == reference) {
                    return Err(invalid(locale, phrase(locale, Key::DuplicateSurface)));
                }
                let value = bus
                    .request(
                        Some(self.state.account_id.clone()),
                        "surface",
                        "surface.get",
                        json!({"surface_ref":reference}),
                    )
                    .await?;
                if !value.is_null() {
                    cards.rows.push(Card::parse(locale, &value, conversation, reference)?);
                }
            }
            let next = page.get("next_cursor").cloned().unwrap_or(Value::Null);
            if next.is_null() {
                return Ok(cards);
            }
            if !next.is_string() || next == cursor {
                return Err(invalid(locale, phrase(locale, Key::CursorDidNotAdvance)));
            }
            cursor = next;
        }
        cards.notice = Some(i18n::say(locale, Key::FirstCards, &[("count", Arg::Count(100))]));
        Ok(cards)
    }
}
