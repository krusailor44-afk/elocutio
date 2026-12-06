//! Deterministic, offline writing rules, quotation-aware filtering, grammar
//! teaching examples, and local readability metrics.
//!
//! These checks complement Harper's built-in `LintGroup` without duplicating it:
//! - Quotation range detection so direct quotes are not flagged as errors.
//! - High-confidence subject-verb agreement, count-vs-mass noun (`less`/`fewer`),
//!   and confused-word (`Your`/`You're`) catches where Harper has gaps.
//! - Context-aware word-choice and conciseness phrase improvements (distinct from
//!   correctness, preserving domain terms, qualifiers, and quotations).
//! - Paired `Incorrect` / `Correct` teaching examples for grammar rules.
//! - Local word count, sentence count, and Flesch Reading Ease estimate.

use elocutio_core::{Category, Severity};
use serde::{Deserialize, Serialize};

/// One deterministic supplemental edit produced by [`supplemental_local_edits`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalSupplementalEdit {
    pub rule_name: &'static str,
    pub category: Category,
    pub severity: Severity,
    pub char_start: usize,
    pub char_end: usize,
    pub original: String,
    /// Ordered replacements (strongest first; optional 2nd only when meaningful).
    pub replacements: Vec<String>,
    pub explanation: String,
    pub example_incorrect: Option<String>,
    pub example_correct: Option<String>,
}

/// Locally computed document metrics (no network calls).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextMetrics {
    pub word_count: usize,
    pub sentence_count: usize,
    pub syllable_count: usize,
    /// Flesch Reading Ease estimate clamped to `0.0..=100.0` (rounded to 1 decimal).
    pub readability_score: f64,
    /// Human-readable label for [`Self::readability_score`].
    pub readability_label: String,
}

/// Finds `(char_start, char_end)` spans of double-quoted text (`"..."` and `“...”`)
/// within each line so grammar/style rules do not flag quoted examples or dialogue.
pub fn quoted_char_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut open_straight: Option<usize> = None;
    let mut open_curly: Option<usize> = None;

    for (idx, ch) in text.chars().enumerate() {
        match ch {
            '\n' | '\r' => {
                // Keep quotation tracking bounded to a single line/paragraph so an
                // unclosed quote never suppresses the rest of a document.
                open_straight = None;
                open_curly = None;
            }
            '"' => {
                if let Some(start) = open_straight.take() {
                    if idx > start + 1 {
                        ranges.push((start, idx + 1));
                    }
                } else {
                    open_straight = Some(idx);
                }
            }
            '“' => {
                open_curly = Some(idx);
            }
            '”' => {
                if let Some(start) = open_curly.take()
                    && idx > start + 1
                {
                    ranges.push((start, idx + 1));
                }
            }
            _ => {}
        }
    }
    ranges
}

/// Returns `true` when `[start, end)` overlaps any double-quoted span.
pub fn is_in_quoted_range(start: usize, end: usize, ranges: &[(usize, usize)]) -> bool {
    ranges
        .iter()
        .any(|&(q_start, q_end)| start < q_end && q_start < end)
}

/// Returns a short `(incorrect, correct)` teaching example pair for common grammar/usage rules.
pub fn grammar_example_for_rule(rule_name: &str) -> Option<(&'static str, &'static str)> {
    match rule_name {
        "PronounVerbAgreement" | "LocalPronounVerbAgreement" => {
            Some(("We is ready to launch.", "We are ready to launch."))
        }
        "MassNouns" | "LocalCountNounFewer" => Some((
            "Our team has less projects this quarter.",
            "Our team has fewer projects this quarter.",
        )),
        "AnA" => Some(("She ate a apple.", "She ate an apple.")),
        "IrregularPastParticiple" => Some(("They have went already.", "They have gone already.")),
        "RepeatedWords" => Some(("Check the the final draft.", "Check the final draft.")),
        "ThenThan" => Some(("This is faster then before.", "This is faster than before.")),
        "ThereTheirTheyre" => Some((
            "Their going to launch tomorrow.",
            "They're going to launch tomorrow.",
        )),
        "LocalYourYoure" => Some((
            "Your welcome to review the draft.",
            "You're welcome to review the draft.",
        )),
        _ => None,
    }
}

/// Computes local word count, sentence count, and a labeled Flesch Reading Ease estimate.
pub fn compute_text_metrics(text: &str) -> TextMetrics {
    let words: Vec<&str> = text
        .split_whitespace()
        .filter(|w| w.chars().any(char::is_alphanumeric))
        .collect();
    let word_count = words.len();

    if word_count == 0 {
        return TextMetrics {
            word_count: 0,
            sentence_count: 0,
            syllable_count: 0,
            readability_score: 0.0,
            readability_label: "Not enough text".to_string(),
        };
    }

    let mut sentence_count = 0usize;
    let chars: Vec<char> = text.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        if matches!(ch, '.' | '!' | '?') && chars.get(idx + 1).is_none_or(|c| c.is_whitespace()) {
            sentence_count += 1;
        }
    }
    let sentence_count = sentence_count.max(1);
    let syllable_count: usize = words.iter().map(|w| count_syllables(w)).sum();

    let w = word_count as f64;
    let s = sentence_count as f64;
    let sy = syllable_count as f64;
    let raw_flesch = 206.835 - 1.015 * (w / s) - 84.6 * (sy / w);
    let clamped = raw_flesch.clamp(0.0, 100.0);
    let readability_score = (clamped * 10.0).round() / 10.0;

    let readability_label = if word_count < 8 {
        "Short snippet"
    } else if readability_score >= 80.0 {
        "Easy to read"
    } else if readability_score >= 60.0 {
        "Plain English"
    } else if readability_score >= 45.0 {
        "Standard"
    } else if readability_score >= 30.0 {
        "Detailed"
    } else {
        "Dense"
    }
    .to_string();

    TextMetrics {
        word_count,
        sentence_count,
        syllable_count,
        readability_score,
        readability_label,
    }
}

fn count_syllables(word: &str) -> usize {
    let cleaned: String = word
        .chars()
        .filter(|c| c.is_alphabetic())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if cleaned.is_empty() {
        return 1;
    }
    if cleaned.len() <= 3 {
        return 1;
    }
    let bytes = cleaned.as_bytes();
    let is_vowel = |b: u8| matches!(b, b'a' | b'e' | b'i' | b'o' | b'u' | b'y');
    let mut count = 0usize;
    let mut prev_vowel = false;
    for &b in bytes {
        let v = is_vowel(b);
        if v && !prev_vowel {
            count += 1;
        }
        prev_vowel = v;
    }
    if cleaned.ends_with('e') && !cleaned.ends_with("le") && count > 1 {
        count -= 1;
    }
    count.max(1)
}

#[derive(Debug, Clone)]
struct WordToken {
    lower: String,
    raw: String,
    char_start: usize,
    char_end: usize,
}

fn tokenize_words(text: &str) -> Vec<WordToken> {
    let mut tokens = Vec::new();
    let mut start: Option<usize> = None;
    let mut buf = String::new();

    for (idx, ch) in text.char_indices() {
        let char_idx = text[..idx].chars().count();
        if ch.is_alphanumeric() || ch == '\'' || ch == '’' {
            if start.is_none() {
                start = Some(char_idx);
            }
            buf.push(ch);
        } else if let Some(s) = start.take() {
            tokens.push(WordToken {
                lower: buf.to_ascii_lowercase(),
                raw: std::mem::take(&mut buf),
                char_start: s,
                char_end: char_idx,
            });
        }
    }
    if let Some(s) = start {
        let end = text.chars().count();
        tokens.push(WordToken {
            lower: buf.to_ascii_lowercase(),
            raw: buf,
            char_start: s,
            char_end: end,
        });
    }
    tokens
}

fn char_slice(chars: &[char], start: usize, end: usize) -> String {
    chars[start..end].iter().collect()
}

fn match_leading_case(template: &str, replacement: &str) -> String {
    let starts_upper = template.chars().next().is_some_and(char::is_uppercase);
    if !starts_upper {
        return replacement.to_string();
    }
    let mut out = String::new();
    let mut chars = replacement.chars();
    if let Some(first) = chars.next() {
        for c in first.to_uppercase() {
            out.push(c);
        }
        out.extend(chars);
    }
    out
}

const COUNTABLE_PLURAL_NOUNS: &[&str] = &[
    "projects",
    "items",
    "bugs",
    "errors",
    "issues",
    "users",
    "customers",
    "people",
    "days",
    "weeks",
    "months",
    "years",
    "hours",
    "minutes",
    "tasks",
    "meetings",
    "options",
    "changes",
    "steps",
    "lines",
    "words",
    "files",
    "commits",
    "requests",
    "teams",
    "features",
    "tickets",
    "emails",
    "messages",
    "tests",
    "cases",
    "examples",
    "reasons",
    "mistakes",
    "problems",
    "questions",
    "comments",
    "reviews",
];

struct PhraseRule {
    rule_name: &'static str,
    pattern: &'static [&'static str],
    replacement: &'static str,
    alternative: Option<&'static str>,
    category: Category,
    explanation: &'static str,
}

const PHRASE_RULES: &[PhraseRule] = &[
    PhraseRule {
        rule_name: "LocalWordChoiceNominalization",
        pattern: &["did", "a", "review", "of"],
        replacement: "reviewed",
        alternative: None,
        category: Category::WordChoice,
        explanation: "Use a direct verb instead of \"did a review of\" for precision and concision.",
    },
    PhraseRule {
        rule_name: "LocalWordChoiceNominalization",
        pattern: &["made", "a", "decision", "to"],
        replacement: "decided to",
        alternative: None,
        category: Category::WordChoice,
        explanation: "Use the direct verb \"decided to\" for clearer, more active phrasing.",
    },
    PhraseRule {
        rule_name: "LocalWordChoiceNominalization",
        pattern: &["conducted", "an", "investigation", "of"],
        replacement: "investigated",
        alternative: None,
        category: Category::WordChoice,
        explanation: "Replace the noun phrase with \"investigated\" for directness.",
    },
    PhraseRule {
        rule_name: "LocalWordChoiceNominalization",
        pattern: &["gave", "a", "presentation", "on"],
        replacement: "presented",
        alternative: None,
        category: Category::WordChoice,
        explanation: "Replace \"gave a presentation on\" with \"presented\" for concision.",
    },
    PhraseRule {
        rule_name: "LocalConciseSubordinator",
        pattern: &["due", "to", "the", "fact", "that"],
        replacement: "because",
        alternative: Some("since"),
        category: Category::Conciseness,
        explanation: "Replace \"due to the fact that\" with \"because\" to tighten the sentence.",
    },
    PhraseRule {
        rule_name: "LocalConciseSubordinator",
        pattern: &["in", "spite", "of", "the", "fact", "that"],
        replacement: "although",
        alternative: Some("even though"),
        category: Category::Conciseness,
        explanation: "Replace \"in spite of the fact that\" with \"although\" for concision.",
    },
    PhraseRule {
        rule_name: "LocalConciseTimePhrase",
        pattern: &["at", "this", "point", "in", "time"],
        replacement: "now",
        alternative: Some("currently"),
        category: Category::Conciseness,
        explanation: "Replace \"at this point in time\" with \"now\" to remove filler words.",
    },
    PhraseRule {
        rule_name: "LocalConciseConditional",
        pattern: &["in", "the", "event", "that"],
        replacement: "if",
        alternative: None,
        category: Category::Conciseness,
        explanation: "Use \"if\" instead of \"in the event that\" for clearer conditional phrasing.",
    },
    PhraseRule {
        rule_name: "LocalWordChoiceQuantifier",
        pattern: &["a", "large", "number", "of"],
        replacement: "many",
        alternative: Some("numerous"),
        category: Category::WordChoice,
        explanation: "Replace \"a large number of\" with \"many\" for sharper, more direct wording.",
    },
    PhraseRule {
        rule_name: "LocalConciseModal",
        pattern: &["has", "the", "ability", "to"],
        replacement: "can",
        alternative: None,
        category: Category::Conciseness,
        explanation: "Replace \"has the ability to\" with \"can\" for directness.",
    },
    PhraseRule {
        rule_name: "LocalConciseModal",
        pattern: &["have", "the", "ability", "to"],
        replacement: "can",
        alternative: None,
        category: Category::Conciseness,
        explanation: "Replace \"have the ability to\" with \"can\" for directness.",
    },
    PhraseRule {
        rule_name: "LocalConciseInfinitive",
        pattern: &["in", "order", "to"],
        replacement: "to",
        alternative: None,
        category: Category::Conciseness,
        explanation: "\"to\" usually conveys the same purpose more concisely than \"in order to\".",
    },
];

/// Runs high-confidence deterministic grammar, confused-word, word-choice, and
/// conciseness checks on `text`, skipping anything inside double quotations.
pub fn supplemental_local_edits(text: &str) -> Vec<LocalSupplementalEdit> {
    if text.trim().is_empty() {
        return Vec::new();
    }

    let chars: Vec<char> = text.chars().collect();
    let tokens = tokenize_words(text);
    let quoted = quoted_char_ranges(text);
    let mut edits = Vec::new();

    // 1. Subject-verb agreement on plural pronouns followed directly by singular copula.
    for pair in tokens.windows(2) {
        let (subj, verb) = (&pair[0], &pair[1]);
        if verb.char_start.saturating_sub(subj.char_end) > 2 {
            continue;
        }
        let gap = char_slice(&chars, subj.char_end, verb.char_start);
        if gap != " " {
            continue;
        }
        if is_in_quoted_range(verb.char_start, verb.char_end, &quoted) {
            continue;
        }
        let replacement = match (subj.lower.as_str(), verb.lower.as_str()) {
            ("we" | "you" | "they", "is") => Some("are"),
            ("we" | "you" | "they", "was") => Some("were"),
            _ => None,
        };
        if let Some(repl) = replacement {
            let orig = verb.raw.clone();
            let (inc, cor) = grammar_example_for_rule("LocalPronounVerbAgreement")
                .map(|(a, b)| (Some(a.to_string()), Some(b.to_string())))
                .unwrap_or((None, None));
            edits.push(LocalSupplementalEdit {
                rule_name: "LocalPronounVerbAgreement",
                category: Category::Grammar,
                severity: Severity::High,
                char_start: verb.char_start,
                char_end: verb.char_end,
                original: orig.clone(),
                replacements: vec![match_leading_case(&orig, repl)],
                explanation: format!(
                    "\"{}\" takes the plural verb \"{}\".",
                    subj.raw,
                    match_leading_case(&orig, repl)
                ),
                example_incorrect: inc,
                example_correct: cor,
            });
        }
    }

    // 2. Count vs. mass nouns: `less` + plural countable noun -> `fewer`.
    for pair in tokens.windows(2) {
        let (det, noun) = (&pair[0], &pair[1]);
        if det.lower != "less" {
            continue;
        }
        let gap = char_slice(&chars, det.char_end, noun.char_start);
        if gap != " " {
            continue;
        }
        if is_in_quoted_range(det.char_start, noun.char_end, &quoted) {
            continue;
        }
        if COUNTABLE_PLURAL_NOUNS.contains(&noun.lower.as_str()) {
            let orig = det.raw.clone();
            let repl = match_leading_case(&orig, "fewer");
            let (inc, cor) = grammar_example_for_rule("LocalCountNounFewer")
                .map(|(a, b)| (Some(a.to_string()), Some(b.to_string())))
                .unwrap_or((None, None));
            edits.push(LocalSupplementalEdit {
                rule_name: "LocalCountNounFewer",
                category: Category::Grammar,
                severity: Severity::Medium,
                char_start: det.char_start,
                char_end: det.char_end,
                original: orig,
                replacements: vec![repl],
                explanation: format!(
                    "Use \"fewer\" with countable plural nouns like \"{}\".",
                    noun.raw
                ),
                example_incorrect: inc,
                example_correct: cor,
            });
        }
    }

    // 3. Confused word: Your welcome -> You're welcome in a reply or invitation.
    for idx in 0..tokens.len().saturating_sub(1) {
        let (first, second) = (&tokens[idx], &tokens[idx + 1]);
        if first.lower != "your" || second.lower != "welcome" {
            continue;
        }
        if char_slice(&chars, first.char_end, second.char_start) != " " {
            continue;
        }
        if is_in_quoted_range(first.char_start, second.char_end, &quoted) {
            continue;
        }
        let before = chars[..first.char_start]
            .iter()
            .rev()
            .find(|ch| !ch.is_whitespace());
        if !matches!(before, None | Some('.' | '!' | '?')) {
            continue;
        }

        let after = chars[second.char_end..]
            .iter()
            .find(|ch| !ch.is_whitespace());
        let standalone = matches!(after, None | Some('.' | '!' | '?'));
        // Require a familiar infinitive after "to". It can also introduce a
        // recipient, as in "Your welcome to the team meant a lot."
        let invitation = tokens.get(idx + 2..idx + 4).is_some_and(|tail| {
            let [to, verb] = tail else { return false };
            to.lower == "to"
                && matches!(
                    verb.lower.as_str(),
                    "ask"
                        | "contact"
                        | "download"
                        | "inspect"
                        | "join"
                        | "read"
                        | "review"
                        | "share"
                        | "try"
                        | "use"
                )
                && char_slice(&chars, second.char_end, to.char_start) == " "
                && char_slice(&chars, to.char_end, verb.char_start) == " "
        });
        if !standalone && !invitation {
            continue;
        }
        let orig = first.raw.clone();
        let repl = match_leading_case(&orig, "you're");
        let (inc, cor) = grammar_example_for_rule("LocalYourYoure")
            .map(|(a, b)| (Some(a.to_string()), Some(b.to_string())))
            .unwrap_or((None, None));
        edits.push(LocalSupplementalEdit {
            rule_name: "LocalYourYoure",
            category: Category::Grammar,
            severity: Severity::High,
            char_start: first.char_start,
            char_end: first.char_end,
            original: orig,
            replacements: vec![repl],
            explanation: "Use \"You're\" (you are) instead of the possessive \"Your\".".to_string(),
            example_incorrect: inc,
            example_correct: cor,
        });
    }

    // 4. Context-aware word choice & conciseness phrases.
    for rule in PHRASE_RULES {
        let len = rule.pattern.len();
        if tokens.len() < len {
            continue;
        }
        for idx in 0..=tokens.len() - len {
            let window = &tokens[idx..idx + len];
            if !window
                .iter()
                .zip(rule.pattern.iter())
                .all(|(tok, pat)| tok.lower == *pat)
            {
                continue;
            }
            let contiguous_spaces = window.windows(2).all(|pair| {
                pair[1].char_start > pair[0].char_end
                    && char_slice(&chars, pair[0].char_end, pair[1].char_start) == " "
            });
            if !contiguous_spaces {
                continue;
            }
            let start = window[0].char_start;
            let end = window[len - 1].char_end;
            if is_in_quoted_range(start, end, &quoted) {
                continue;
            }
            // Preserve "so as in order to" or clause-initial "In order to..." when preceded by comma? No, keep "in order to" only when contiguous.
            let orig = char_slice(&chars, start, end);
            let mut replacements = vec![match_leading_case(&orig, rule.replacement)];
            if let Some(alt) = rule.alternative {
                replacements.push(match_leading_case(&orig, alt));
            }
            edits.push(LocalSupplementalEdit {
                rule_name: rule.rule_name,
                category: rule.category,
                severity: Severity::Low,
                char_start: start,
                char_end: end,
                original: orig,
                replacements,
                explanation: rule.explanation.to_string(),
                example_incorrect: None,
                example_correct: None,
            });
        }
    }

    edits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catches_subject_verb_agreement_and_preserves_singular_team() {
        let edits = supplemental_local_edits("We is ready. The team is ready.");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].original, "is");
        assert_eq!(edits[0].replacements, vec!["are"]);
    }

    #[test]
    fn catches_less_with_countable_nouns_and_preserves_mass_nouns() {
        let bad = supplemental_local_edits("Our team has less projects this quarter.");
        assert_eq!(bad.len(), 1);
        assert_eq!(bad[0].original, "less");
        assert_eq!(bad[0].replacements, vec!["fewer"]);

        let good = supplemental_local_edits("We have less time and less feedback.");
        assert!(good.is_empty());
    }

    #[test]
    fn catches_your_welcome_but_preserves_noun_phrase() {
        for text in [
            "Thanks for the help. Your welcome!",
            "Your welcome to review the draft.",
        ] {
            let edits = supplemental_local_edits(text);
            assert_eq!(edits.len(), 1, "{text}");
            assert_eq!(edits[0].replacements, vec!["You're"], "{text}");
        }

        let good = supplemental_local_edits("Thank you for your welcome message.");
        assert!(good.is_empty());
    }

    #[test]
    fn preserves_welcome_as_a_possessive_noun() {
        for text in [
            "Your welcome made us feel at home.",
            "Your welcome\nmade us feel at home.",
            "Your welcome to the team meant a lot.",
            "It was your welcome.",
            "We remember your welcome!",
        ] {
            assert!(supplemental_local_edits(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn suppresses_edits_inside_quotations() {
        let quoted = supplemental_local_edits("He wrote, \"We is ready\" in the ticket.");
        assert!(quoted.is_empty());
    }

    #[test]
    fn suggests_word_choice_and_conciseness_with_case_preservation() {
        let wc = supplemental_local_edits("We did a review of the proposal.");
        assert_eq!(wc.len(), 1);
        assert_eq!(wc[0].category, Category::WordChoice);
        assert_eq!(wc[0].replacements, vec!["reviewed"]);

        let conc = supplemental_local_edits(
            "Due to the fact that the report arrived late, we moved the meeting.",
        );
        assert_eq!(conc.len(), 1);
        assert_eq!(conc[0].category, Category::Conciseness);
        assert_eq!(conc[0].replacements, vec!["Because", "Since"]);
    }

    #[test]
    fn computes_readability_metrics() {
        let metrics = compute_text_metrics(
            "Our team shipped the update on Friday. Every test passed cleanly.",
        );
        assert_eq!(metrics.word_count, 11);
        assert_eq!(metrics.sentence_count, 2);
        assert!(metrics.readability_score > 0.0);
        assert_ne!(metrics.readability_label, "Not enough text");
    }
}
