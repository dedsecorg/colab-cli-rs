use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use super::*;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceEntry {
    pub id: String,
    pub canonical_key: String,
    pub url: String,
    pub title: String,
    pub license: Option<String>,
    pub has_code: bool,
    pub score: u8,
    pub note: Option<String>,
}

impl SourceEntry {
    pub fn effective_score(&self) -> u8 {
        let clamped = self.score.min(SCORE_CRITICAL);
        if clamped == SCORE_DEAD_END {
            return SCORE_DEAD_END;
        }
        if self.has_code && requires_license_notice(self.license.as_deref()) {
            clamped.max(SCORE_REFERENCE)
        } else {
            clamped
        }
    }

    pub fn license_label(&self) -> &str {
        self.license.as_deref().unwrap_or("UNSPECIFIED")
    }
}

pub fn requires_license_notice(spdx: Option<&str>) -> bool {
    let Some(raw) = spdx.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let up = raw.to_ascii_uppercase();
    if matches!(
        up.as_str(),
        "NOASSERTION" | "NONE" | "OTHER" | "UNKNOWN" | "UNSPECIFIED" | "UNLICENSED" | "PROPRIETARY"
    ) || up.starts_with("SEE LICENSE")
    {
        return true;
    }
    [
        "GPL", "AGPL", "LGPL", "MPL", "EPL", "CDDL", "EUPL", "CC-BY-SA", "CC-BY-NC",
    ]
    .iter()
    .any(|prefix| up.contains(prefix))
}

#[derive(Debug, Default, Clone)]
pub struct SourceLedger {
    entries: Vec<SourceEntry>,
    by_key: HashMap<String, usize>,
    repo_licenses: HashMap<String, String>,
}

impl SourceLedger {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.by_key.clear();
        self.repo_licenses.clear();
    }

    pub fn restore_entries(&mut self, entries: Vec<SourceEntry>) {
        self.entries.clear();
        self.by_key.clear();
        for (idx, entry) in entries.into_iter().enumerate() {
            self.by_key.insert(entry.canonical_key.clone(), idx);
            self.entries.push(entry);
        }
    }

    pub fn entries(&self) -> &[SourceEntry] {
        &self.entries
    }

    pub fn get_by_key(&self, canonical_key: &str) -> Option<&SourceEntry> {
        self.by_key
            .get(canonical_key)
            .and_then(|&idx| self.entries.get(idx))
    }

    pub fn get_by_id(&self, id: &str) -> Option<&SourceEntry> {
        let norm = normalize_source_id(id)?;
        self.entries.iter().find(|e| e.id == norm)
    }

    pub fn cached_repo_license(&self, owner: &str, repo: &str) -> Option<String> {
        let key = format!(
            "{}/{}",
            owner.to_ascii_lowercase(),
            repo.to_ascii_lowercase()
        );
        self.repo_licenses.get(&key).cloned()
    }

    pub fn cache_repo_license(&mut self, owner: &str, repo: &str, spdx: &str) {
        let key = format!(
            "{}/{}",
            owner.to_ascii_lowercase(),
            repo.to_ascii_lowercase()
        );
        self.repo_licenses.insert(key, spdx.to_string());
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &mut self,
        canonical_key: impl Into<String>,
        url: impl Into<String>,
        title: impl Into<String>,
        license: Option<String>,
        has_code: bool,
        default_score: u8,
        note: Option<String>,
    ) -> SourceEntry {
        let key = canonical_key.into();
        let clamped = default_score.min(SCORE_CRITICAL);
        if let Some(&idx) = self.by_key.get(&key) {
            let entry = &mut self.entries[idx];
            entry.has_code |= has_code;
            if entry.license.is_none() && license.is_some() {
                entry.license = license;
            }
            if clamped > entry.score && entry.score != SCORE_DEAD_END {
                entry.score = clamped;
            }
            if let Some(n) = note.filter(|s| !s.trim().is_empty()) {
                entry.note = Some(n);
            }
            return entry.clone();
        }

        let id = format!("S{}", self.entries.len() + 1);
        let entry = SourceEntry {
            id,
            canonical_key: key.clone(),
            url: url.into(),
            title: title.into(),
            license,
            has_code,
            score: clamped,
            note: note.filter(|s| !s.trim().is_empty()),
        };
        let idx = self.entries.len();
        self.entries.push(entry.clone());
        self.by_key.insert(key, idx);
        entry
    }

    pub fn annotate(&mut self, id: &str, score: u8, note: Option<String>) -> Result<SourceEntry> {
        let norm = normalize_source_id(id)
            .ok_or_else(|| anyhow!("Invalid source ID '{id}'. Expected S1, S2, ..."))?;
        let entry = self
            .entries
            .iter_mut()
            .find(|e| e.id == norm)
            .ok_or_else(|| anyhow!("Source '{norm}' not found in active session ledger."))?;
        entry.score = score.min(SCORE_CRITICAL);
        if let Some(n) = note {
            let trimmed = n.trim();
            entry.note = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        Ok(entry.clone())
    }

    pub fn ingest_inline_markers(&mut self, text: &str) -> usize {
        let mut updated = 0usize;
        let mut rest = text;
        while let Some(open) = rest.find("[S") {
            let after_open = &rest[open + 1..];
            let Some(close) = after_open.find(']') else {
                break;
            };
            let candidate = &after_open[..close];
            if !candidate.contains('\n') {
                if let Some((id_part, rhs)) = candidate.split_once(':') {
                    if let Some(norm_id) = normalize_source_id(id_part.trim()) {
                        let (score_str, note_opt) = match rhs.split_once('|') {
                            Some((s, n)) => (s.trim(), Some(n.trim().to_string())),
                            None => (rhs.trim(), None),
                        };
                        if let Ok(sc) = score_str.parse::<u8>() {
                            if sc <= SCORE_CRITICAL && self.annotate(&norm_id, sc, note_opt).is_ok()
                            {
                                updated += 1;
                            }
                        }
                    }
                }
            }
            rest = &after_open[close + 1..];
        }
        updated
    }

    pub fn format_eviction_breadcrumbs(&self, active_context_blob: &str) -> Option<String> {
        let mut surviving: Vec<&SourceEntry> = self
            .entries
            .iter()
            .filter(|e| {
                e.effective_score() >= SCORE_REFERENCE
                    && !active_context_blob.contains(&format!("--- BEGIN SOURCE [{} ", e.id))
            })
            .collect();

        if surviving.is_empty() {
            return None;
        }

        surviving.sort_by_key(|b| std::cmp::Reverse(b.effective_score()));

        let mut out = String::from(
            "[Retained Source Ledger (raw payloads trimmed from window; preserve attribution & license terms)]:\n",
        );
        for e in surviving {
            let note_part = e
                .note
                .as_deref()
                .map(|n| format!(" — {n}"))
                .unwrap_or_default();
            out.push_str(&format!(
                "- [{} | score {}/3 | license: {}] {} ({}){}\n",
                e.id,
                e.effective_score(),
                e.license_label(),
                e.title,
                e.url,
                note_part
            ));
        }
        Some(out.trim_end().to_string())
    }

    pub fn format_sources_report(&self) -> String {
        if self.entries.is_empty() {
            return "[colab] Source ledger is empty in this session.".to_string();
        }
        let mut out = format!(
            "[colab] Session Source Ledger ({} source(s) in RAM):\n",
            self.entries.len()
        );
        for e in &self.entries {
            let eff = e.effective_score();
            let floor_tag = if eff > e.score {
                " (license-pinned)"
            } else {
                ""
            };
            let note_part = e
                .note
                .as_deref()
                .map(|n| format!(" — \"{n}\""))
                .unwrap_or_default();
            out.push_str(&format!(
                "  [{}] score={}/3{} | license={} | {} -> {}{}\n",
                e.id,
                eff,
                floor_tag,
                e.license_label(),
                e.title,
                e.url,
                note_part
            ));
        }
        out.trim_end().to_string()
    }
}

fn normalize_source_id(raw: &str) -> Option<String> {
    let t = raw.trim();
    let digits = t.strip_prefix('S').or_else(|| t.strip_prefix('s'))?;
    let n: usize = digits.parse().ok()?;
    if n == 0 {
        return None;
    }
    Some(format!("S{n}"))
}
