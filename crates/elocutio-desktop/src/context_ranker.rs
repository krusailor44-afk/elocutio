use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use harper_core::Document;
use harper_core::linting::{Lint, LintGroup, LintKind, Suggestion};
use harper_core::spell::{Dictionary, suggest_correct_spelling};

const MAX_CONTEXT_SIDE_CHARS: usize = 160;
const MAX_CANDIDATES_TO_SCORE: usize = 24;
const MAX_RETURNED_SPELLING_SUGGESTIONS: usize = 5;
const MAX_RERANK_ISSUES: usize = 12;
const MAX_RERANK_BUDGET: Duration = Duration::from_millis(25);

/// Reranks single-word spelling, typo, and confusable-word suggestions using
/// a bounded local sentence window, English collocations, dictionary priors,
/// and `harper-core` grammar/lint elimination.
pub fn rerank_organized_lints(
    source_text: &str,
    organized: &mut BTreeMap<String, Vec<Lint>>,
    linter: &mut LintGroup,
    dictionary: &impl Dictionary,
) -> usize {
    rerank_organized_lints_with_limits(
        source_text,
        organized,
        linter,
        dictionary,
        MAX_RERANK_ISSUES,
        MAX_RERANK_BUDGET,
    )
}

/// Reranks organized lints up to `max_issues` and `budget`, returning how many lints were scored.
pub fn rerank_organized_lints_with_limits(
    source_text: &str,
    organized: &mut BTreeMap<String, Vec<Lint>>,
    linter: &mut LintGroup,
    dictionary: &impl Dictionary,
    max_issues: usize,
    budget: Duration,
) -> usize {
    let source_chars: Vec<char> = source_text.chars().collect();
    if source_chars.is_empty() || max_issues == 0 {
        return 0;
    }

    let started = Instant::now();
    let mut reranked = 0usize;
    for lints in organized.values_mut() {
        for lint in lints.iter_mut() {
            if reranked >= max_issues || started.elapsed() >= budget {
                return reranked;
            }
            rerank_lint_suggestions(&source_chars, lint, linter, dictionary);
            reranked += 1;
        }
    }
    reranked
}

/// Reranks `lint.suggestions` in place when `lint` has multiple replacement
/// candidates for a spelling, typo, grammar, or confusable-word span.
pub fn rerank_lint_suggestions(
    source_chars: &[char],
    lint: &mut Lint,
    linter: &mut LintGroup,
    dictionary: &impl Dictionary,
) {
    if lint.suggestions.is_empty() || lint.span.is_empty() || lint.span.end > source_chars.len() {
        return;
    }
    if !should_rerank_kind(lint.lint_kind) {
        return;
    }

    let orig_chars = &source_chars[lint.span.start..lint.span.end];
    let mut candidates = lint.suggestions.clone();
    if matches!(lint.lint_kind, LintKind::Spelling | LintKind::Typo) {
        expand_spelling_candidates(orig_chars, &mut candidates, dictionary);
    }
    if candidates.len() <= 1 {
        return;
    }

    let prev_word = preceding_word(source_chars, lint.span.start);
    let next_word = following_word(source_chars, lint.span.end);
    let (prefix, suffix) = extract_local_sentence(source_chars, lint.span.start, lint.span.end);
    let prefix_char_len = prefix.chars().count();

    let score_count = candidates.len().min(MAX_CANDIDATES_TO_SCORE);
    let mut scored: Vec<(i32, usize, Suggestion)> = Vec::with_capacity(score_count);

    for (orig_idx, suggestion) in candidates.iter().take(score_count).enumerate() {
        let score = match suggestion {
            Suggestion::ReplaceWith(repl_chars) => {
                let cand: String = repl_chars.iter().collect();
                if cand.is_empty() || cand.chars().any(char::is_whitespace) {
                    -(orig_idx as i32) * 4 - 100
                } else {
                    score_candidate(
                        &cand,
                        orig_idx,
                        prev_word.as_deref(),
                        next_word.as_deref(),
                        &prefix,
                        prefix_char_len,
                        &suffix,
                        linter,
                        dictionary,
                    )
                }
            }
            Suggestion::InsertAfter(_) | Suggestion::Remove => -(orig_idx as i32) * 4 - 100,
        };
        scored.push((score, orig_idx, suggestion.clone()));
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let keep_len = if matches!(lint.lint_kind, LintKind::Spelling | LintKind::Typo) {
        lint.suggestions
            .len()
            .max(MAX_RETURNED_SPELLING_SUGGESTIONS)
            .min(scored.len())
    } else {
        lint.suggestions.len().min(scored.len())
    };
    lint.suggestions = scored
        .into_iter()
        .take(keep_len)
        .map(|(_, _, suggestion)| suggestion)
        .collect();
}

fn expand_spelling_candidates(
    orig_chars: &[char],
    candidates: &mut Vec<Suggestion>,
    dictionary: &impl Dictionary,
) {
    if orig_chars.is_empty() || orig_chars.iter().any(|c| c.is_whitespace()) {
        return;
    }
    let starts_upper = orig_chars.first().is_some_and(|c| c.is_uppercase());
    let mut seen: Vec<String> = candidates
        .iter()
        .filter_map(|s| match s {
            Suggestion::ReplaceWith(chars) => Some(chars.iter().collect::<String>()),
            _ => None,
        })
        .collect();

    for extra in suggest_correct_spelling(orig_chars, MAX_CANDIDATES_TO_SCORE, 2, dictionary) {
        if candidates.len() >= MAX_CANDIDATES_TO_SCORE {
            break;
        }
        let mut word: String = extra.iter().collect();
        if starts_upper
            && let Some(first) = word.chars().next()
            && first.is_lowercase()
        {
            let mut capped = String::with_capacity(word.len());
            for ch in first.to_uppercase() {
                capped.push(ch);
            }
            capped.push_str(&word[first.len_utf8()..]);
            word = capped;
        }
        if !seen.iter().any(|existing| existing == &word) {
            seen.push(word.clone());
            candidates.push(Suggestion::ReplaceWith(word.chars().collect()));
        }
    }
}

fn should_rerank_kind(kind: LintKind) -> bool {
    matches!(
        kind,
        LintKind::Spelling
            | LintKind::Typo
            | LintKind::Eggcorn
            | LintKind::Malapropism
            | LintKind::Agreement
            | LintKind::Grammar
            | LintKind::Nonstandard
            | LintKind::WordOrder
            | LintKind::Miscellaneous
    )
}

#[allow(clippy::too_many_arguments)]
fn score_candidate(
    cand: &str,
    orig_idx: usize,
    prev_word: Option<&str>,
    next_word: Option<&str>,
    prefix: &str,
    prefix_char_len: usize,
    suffix: &str,
    linter: &mut LintGroup,
    dictionary: &impl Dictionary,
) -> i32 {
    let cand_lower = cand.to_ascii_lowercase();
    let mut score: i32 = -(orig_idx as i32) * 4;

    if let Some(meta) = dictionary
        .get_word_metadata_str(cand)
        .or_else(|| dictionary.get_word_metadata_str(&cand_lower))
    {
        if meta.common {
            score += 14;
        }
        if meta.is_proper_noun() && !meta.is_verb_progressive_form() {
            score -= 18;
        }
        if meta.is_verb_progressive_form() && next_word.is_some_and(is_direction_particle) {
            score += 22;
        }
    }

    score += collocation_boost(prev_word, &cand_lower, next_word);

    let mut candidate_sentence = String::with_capacity(prefix.len() + cand.len() + suffix.len());
    candidate_sentence.push_str(prefix);
    candidate_sentence.push_str(cand);
    candidate_sentence.push_str(suffix);

    let doc = Document::new_markdown_default(&candidate_sentence, dictionary);
    let organized = linter.organized_lints(&doc);

    let cand_end = prefix_char_len + cand.chars().count();
    let mut total_lints = 0i32;
    let mut overlaps_target = false;
    let mut near_target = false;

    for lint in organized.values().flatten() {
        total_lints += 1;
        if lint.span.start < cand_end && prefix_char_len < lint.span.end {
            overlaps_target = true;
        } else if lint.span.start <= cand_end + 12 && lint.span.end + 12 >= prefix_char_len {
            near_target = true;
        }
    }

    if total_lints == 0 {
        score += 30;
    } else {
        if overlaps_target {
            score -= 60;
        }
        if near_target {
            score -= 20;
        }
        score -= total_lints * 8;
    }

    score
}

fn is_direction_particle(word: &str) -> bool {
    matches!(
        word,
        "forward"
            | "ahead"
            | "on"
            | "away"
            | "back"
            | "up"
            | "down"
            | "out"
            | "in"
            | "through"
            | "along"
            | "around"
    )
}

fn collocation_boost(prev_word: Option<&str>, cand_lower: &str, next_word: Option<&str>) -> i32 {
    let mut boost = 0;

    if let Some(next) = next_word {
        boost += right_bigram_boost(cand_lower, next);
    }
    if let Some(prev) = prev_word {
        boost += left_bigram_boost(prev, cand_lower);
    }
    if let (Some(prev), Some(next)) = (prev_word, next_word) {
        boost += trigram_boost(prev, cand_lower, next);
    }

    boost
}

fn right_bigram_boost(cand: &str, next: &str) -> i32 {
    match (cand, next) {
        ("moving", "forward")
        | ("going", "forward")
        | ("looking", "forward")
        | ("step", "forward")
        | ("bring", "forward")
        | ("put", "forward")
        | ("carry", "forward")
        | ("there", "is")
        | ("there", "are")
        | ("there", "was")
        | ("there", "were")
        | ("there", "will")
        | ("there", "would")
        | ("there", "should")
        | ("there", "could")
        | ("there", "can")
        | ("there", "may")
        | ("there", "might")
        | ("there", "has")
        | ("there", "have")
        | ("from", "the")
        | ("from", "our")
        | ("from", "my")
        | ("from", "your")
        | ("from", "this")
        | ("from", "that")
        | ("from", "a")
        | ("from", "an")
        | ("their", "own")
        | ("their", "team")
        | ("their", "work")
        | ("their", "way")
        | ("their", "time")
        | ("they're", "going")
        | ("they're", "not")
        | ("reach", "out")
        | ("follow", "up")
        | ("make", "sure")
        | ("kind", "regards")
        | ("best", "regards")
        | ("right", "now")
        | ("right", "away") => 45,
        ("in", "the")
        | ("on", "the")
        | ("at", "the")
        | ("to", "the")
        | ("for", "the")
        | ("of", "the")
        | ("with", "the")
        | ("by", "the")
        | ("into", "the")
        | ("about", "the")
        | ("as", "well")
        | ("as", "soon")
        | ("at", "least")
        | ("at", "all")
        | ("in", "order")
        | ("on", "time")
        | ("in", "touch")
        | ("so", "far")
        | ("let", "me")
        | ("let", "us") => 25,
        _ => 0,
    }
}

fn left_bigram_boost(prev: &str, cand: &str) -> i32 {
    match (prev, cand) {
        ("thank", "you")
        | ("you", "from")
        | ("thanks", "from")
        | ("hello", "from")
        | ("in", "their")
        | ("on", "their")
        | ("for", "their")
        | ("with", "their")
        | ("by", "their")
        | ("out", "there")
        | ("over", "there")
        | ("right", "there")
        | ("moving", "forward")
        | ("going", "forward")
        | ("looking", "forward")
        | ("kind", "regards")
        | ("best", "regards")
        | ("reach", "out")
        | ("follow", "up") => 35,
        _ => 0,
    }
}

fn trigram_boost(prev: &str, cand: &str, next: &str) -> i32 {
    match (prev, cand, next) {
        ("you", "from", "the")
        | ("you", "from", "our")
        | ("thanks", "from", "the")
        | ("look", "forward", "to")
        | ("looking", "forward", "to") => 30,
        _ => 0,
    }
}

fn extract_local_sentence(source_chars: &[char], start: usize, end: usize) -> (String, String) {
    let lower_bound = start.saturating_sub(MAX_CONTEXT_SIDE_CHARS);
    let mut sent_start = start;
    while sent_start > lower_bound {
        let prev = source_chars[sent_start - 1];
        if prev == '\n' || prev == '\r' {
            break;
        }
        if matches!(prev, '.' | '!' | '?')
            && sent_start < start
            && source_chars
                .get(sent_start)
                .is_some_and(|c| c.is_whitespace())
        {
            break;
        }
        sent_start -= 1;
    }

    let upper_bound = (end + MAX_CONTEXT_SIDE_CHARS).min(source_chars.len());
    let mut sent_end = end;
    while sent_end < upper_bound {
        let ch = source_chars[sent_end];
        if ch == '\n' || ch == '\r' {
            break;
        }
        sent_end += 1;
        if matches!(ch, '.' | '!' | '?') {
            break;
        }
    }

    let prefix: String = source_chars[sent_start..start].iter().collect();
    let suffix: String = source_chars[end..sent_end].iter().collect();
    (prefix, suffix)
}

fn preceding_word(source_chars: &[char], start: usize) -> Option<String> {
    let mut idx = start;
    while idx > 0 && !is_word_char(source_chars[idx - 1]) {
        if matches!(source_chars[idx - 1], '\n' | '\r' | '.' | '!' | '?') {
            return None;
        }
        idx -= 1;
    }
    let word_end = idx;
    while idx > 0 && is_word_char(source_chars[idx - 1]) {
        idx -= 1;
    }
    if idx == word_end {
        None
    } else {
        Some(
            source_chars[idx..word_end]
                .iter()
                .collect::<String>()
                .to_ascii_lowercase(),
        )
    }
}

fn following_word(source_chars: &[char], end: usize) -> Option<String> {
    let mut idx = end;
    while idx < source_chars.len() && !is_word_char(source_chars[idx]) {
        if matches!(source_chars[idx], '\n' | '\r' | '.' | '!' | '?') {
            return None;
        }
        idx += 1;
    }
    let word_start = idx;
    while idx < source_chars.len() && is_word_char(source_chars[idx]) {
        idx += 1;
    }
    if word_start == idx {
        None
    } else {
        Some(
            source_chars[word_start..idx]
                .iter()
                .collect::<String>()
                .to_ascii_lowercase(),
        )
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '\'' || ch == '\u{2019}'
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn ranks_moving_first_for_moing_forward_context() {
        let config = Config::new();
        let dict = Config::dictionary_from_user_dictionary(config.mutable_dictionary.clone());
        let mut linter = config.create_linter();

        let text = "Moing forward I will keep the transaction limited to the budget.";
        let doc = Document::new_markdown_default(text, &dict);
        let mut organized = linter.organized_lints(&doc);

        rerank_organized_lints(text, &mut organized, &mut linter, &dict);

        let spell_lints = organized
            .values()
            .flatten()
            .find(|lint| {
                let chars: Vec<char> = text.chars().collect();
                lint.get_str(&chars) == "Moing"
            })
            .expect("expected Moing to be flagged");

        let top_repl = match spell_lints.suggestions.first() {
            Some(Suggestion::ReplaceWith(chars)) => chars.iter().collect::<String>(),
            other => panic!("unexpected top suggestion: {other:?}"),
        };
        assert_eq!(top_repl, "Moving");
    }

    #[test]
    fn ranks_contextually_valid_word_first_for_homophones_and_typos() {
        let config = Config::new();
        let dict = Config::dictionary_from_user_dictionary(config.mutable_dictionary.clone());
        let mut linter = config.create_linter();

        // Case 1: "thank you form the team" -> "from" should outrank "form"
        let text_from = "Thank you form the team for your help.";
        let chars_from: Vec<char> = text_from.chars().collect();
        let start_from = text_from.find("form").expect("form present");
        let end_from = start_from + "form".len();
        let mut form_lint = Lint {
            span: harper_core::Span::new(start_from, end_from),
            lint_kind: LintKind::Typo,
            suggestions: vec![
                Suggestion::ReplaceWith("form".chars().collect()),
                Suggestion::ReplaceWith("from".chars().collect()),
            ],
            message: "Did you mean from?".to_string(),
            priority: 31,
        };
        rerank_lint_suggestions(&chars_from, &mut form_lint, &mut linter, &dict);
        let top_from = match form_lint.suggestions.first() {
            Some(Suggestion::ReplaceWith(chars)) => chars.iter().collect::<String>(),
            other => panic!("unexpected top suggestion: {other:?}"),
        };
        assert_eq!(top_from, "from");

        // Case 2: "There are apples" -> "There" should outrank "Their"
        let text_there = "Their are apples on the table.";
        let doc_there = Document::new_markdown_default(text_there, &dict);
        let mut organized_there = linter.organized_lints(&doc_there);
        rerank_organized_lints(text_there, &mut organized_there, &mut linter, &dict);

        let there_lint = organized_there
            .values()
            .flatten()
            .find(|lint| {
                let chars: Vec<char> = text_there.chars().collect();
                lint.get_str(&chars).eq_ignore_ascii_case("Their") && !lint.suggestions.is_empty()
            })
            .expect("expected Their are to be flagged");
        let top_there = match there_lint.suggestions.first() {
            Some(Suggestion::ReplaceWith(chars)) => chars.iter().collect::<String>(),
            other => panic!("unexpected top suggestion: {other:?}"),
        };
        assert!(
            top_there.eq_ignore_ascii_case("there"),
            "expected 'there' first, got {top_there:?}"
        );
    }

    #[test]
    fn caps_reranked_issues_and_respects_budget_on_large_documents() {
        let config = Config::new();
        let dict = Config::dictionary_from_user_dictionary(config.mutable_dictionary.clone());
        let mut linter = config.create_linter();

        let text = "Moing forward with teh plan. ".repeat(25);
        let doc = Document::new_markdown_default(&text, &dict);
        let mut organized = linter.organized_lints(&doc);
        let total_lints: usize = organized.values().map(Vec::len).sum();
        assert!(total_lints >= 30);

        let reranked = rerank_organized_lints(&text, &mut organized, &mut linter, &dict);
        assert!(reranked <= MAX_RERANK_ISSUES);

        let zero_budget = rerank_organized_lints_with_limits(
            &text,
            &mut organized,
            &mut linter,
            &dict,
            MAX_RERANK_ISSUES,
            Duration::ZERO,
        );
        assert_eq!(zero_budget, 0);
    }
}
