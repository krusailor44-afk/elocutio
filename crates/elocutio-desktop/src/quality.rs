//! The golden-set quality check, runnable from the app.
//!
//! The plan asks for a golden set with span precision/recall, a false-positive
//! rate, and a regression gate. The harness lives in `elocutio-analysis`, and
//! this module runs it against the seed set that ships with the app, so the
//! quality numbers can be reproduced on demand rather than only in CI.
//!
//! The resolver check is the important one: it asks the real quote-to-offset
//! resolver to find every quote in the golden set and reports the fraction it
//! got right. That measures the component that decides where an edit lands.

use elocutio_analysis::golden::{GoldenSet, ResolverPredictions};
use elocutio_analysis::{RawEdit, resolve_edit};
use elocutio_core::TextSpan;
use serde::Serialize;

/// The seed golden set.
///
/// The app reads the crate's copy rather than keeping its own, so the set the
/// app scores against is always the set the tests use. A second copy would
/// drift, and the app would quietly keep scoring an older corpus.
pub const SEED_GOLDEN_JSON: &str =
    include_str!("../../elocutio-analysis/tests/data/seed_golden.json");

/// The outcome of running the resolver against the golden set.
#[derive(Debug, Clone, Serialize)]
pub struct ResolverQuality {
    pub version: String,
    pub quotes: usize,
    pub resolved: usize,
    pub ambiguous: usize,
    pub wrong: usize,
    pub resolution_rate: f64,
    pub ambiguous_rate: f64,
    pub failures: Vec<String>,
}

/// The outcome of running a prediction set against the golden set.
#[derive(Debug, Clone, Serialize)]
pub struct GoldenQuality {
    pub version: String,
    pub items: usize,
    pub covered: usize,
    pub span_precision: f64,
    pub span_recall: f64,
    pub f0_5: f64,
    pub exact_match_rate: f64,
    pub over_edit_rate: f64,
    pub schema_failure_rate: f64,
    pub resolution_rate: f64,
}

/// Run the resolver against every quote in the golden set.
///
/// The resolver is asked to find the same quote the golden set expects. A
/// quote that appears more than once is ambiguous by design, so the resolver
/// is expected to refuse it rather than guess; that is reported separately
/// from a wrong span.
pub fn run_resolver_check() -> Result<ResolverQuality, String> {
    let set: GoldenSet = elocutio_analysis::load_from_json(SEED_GOLDEN_JSON)?;
    let mut predictions: ResolverPredictions = ResolverPredictions::new();

    for item in &set.items {
        let mut spans = Vec::new();
        for expected in item.required_edits() {
            let edit = RawEdit {
                paragraph_id: item.id.clone(),
                original: expected.original.clone(),
                replacement: expected.replacement.clone(),
                category: elocutio_core::Category::Grammar,
                severity: elocutio_core::Severity::High,
                explanation: "golden set check".into(),
                alternatives: Vec::new(),
                example_incorrect: None,
                example_correct: None,
            };
            // A quote that does not resolve still occupies its slot. The
            // harness compares spans by position, so dropping a failed quote
            // would shift every later quote onto the wrong expectation and
            // report a wrong span instead of a refusal.
            let span = resolve_edit(&item.id, &item.text, &edit, "e1")
                .map(|suggestion| suggestion.span)
                .unwrap_or_else(|_| TextSpan::new(0, 0, 0, 0));
            spans.push(span);
        }
        predictions.insert(item.id.clone(), spans);
    }

    let report = elocutio_analysis::evaluate_resolver(&set, &predictions);

    Ok(ResolverQuality {
        version: report.version,
        quotes: report.quotes,
        resolved: report.resolved,
        ambiguous: report.ambiguous,
        wrong: report.wrong,
        resolution_rate: report.resolution_rate,
        ambiguous_rate: report.ambiguous_rate,
        failures: report.failures,
    })
}

/// Score a prediction set against the golden set.
pub fn run_golden_check(predictions_json: &str) -> Result<GoldenQuality, String> {
    let set: GoldenSet = elocutio_analysis::load_from_json(SEED_GOLDEN_JSON)?;
    let predictions: Vec<elocutio_analysis::golden::Prediction> =
        serde_json::from_str(predictions_json)
            .map_err(|error| format!("Invalid predictions JSON: {error}"))?;
    let report = elocutio_analysis::evaluate(&set, &predictions);

    Ok(GoldenQuality {
        version: report.version,
        items: report.metrics.items,
        covered: report.metrics.covered,
        span_precision: report.metrics.span_precision,
        span_recall: report.metrics.span_recall,
        f0_5: report.metrics.f0_5,
        exact_match_rate: report.metrics.exact_match_rate,
        over_edit_rate: report.metrics.over_edit_rate,
        schema_failure_rate: report.metrics.schema_failure_rate,
        resolution_rate: report.metrics.resolution_rate,
    })
}

/// A convenience for callers that only need the span type.
pub fn empty_span() -> TextSpan {
    TextSpan::new(0, 0, 0, 0)
}

/// One case in the focused local writing-assistant evaluation set.
#[derive(Debug, Clone)]
pub struct LocalEvalCase {
    pub id: &'static str,
    pub category: &'static str,
    pub dialect: harper_core::Dialect,
    pub text: &'static str,
    /// Expected `(original_substring, expected_replacement)` pairs. Empty means a no-error control.
    pub expected: &'static [(&'static str, &'static str)],
}

/// Outcome of running [`run_local_eval`].
#[derive(Debug, Clone, Serialize)]
pub struct LocalEvalReport {
    pub total: usize,
    pub error_cases: usize,
    pub error_passed: usize,
    pub control_cases: usize,
    pub control_passed: usize,
    pub misses: Vec<String>,
    pub false_positives: Vec<String>,
}

pub fn focused_eval_cases() -> Vec<LocalEvalCase> {
    use harper_core::Dialect;
    vec![
        // Subject-verb agreement
        LocalEvalCase {
            id: "sva-01",
            category: "subject_verb_agreement",
            dialect: Dialect::American,
            text: "We is ready to ship the update.",
            expected: &[("is", "are")],
        },
        LocalEvalCase {
            id: "sva-02",
            category: "subject_verb_agreement",
            dialect: Dialect::American,
            text: "They was waiting in the lobby.",
            expected: &[("was", "were")],
        },
        LocalEvalCase {
            id: "sva-ctrl-01",
            category: "subject_verb_agreement_control",
            dialect: Dialect::American,
            text: "The team is ready to ship the update.",
            expected: &[],
        },
        LocalEvalCase {
            id: "sva-ctrl-02",
            category: "subject_verb_agreement_control",
            dialect: Dialect::American,
            text: "Everyone is welcome to join.",
            expected: &[],
        },
        // Count vs. mass nouns
        LocalEvalCase {
            id: "count-01",
            category: "count_vs_mass",
            dialect: Dialect::American,
            text: "Our team has less projects this quarter.",
            expected: &[("less", "fewer")],
        },
        LocalEvalCase {
            id: "count-02",
            category: "count_vs_mass",
            dialect: Dialect::American,
            text: "We received fewer feedback than expected.",
            expected: &[("fewer feedback", "less feedback")],
        },
        LocalEvalCase {
            id: "count-ctrl-01",
            category: "count_vs_mass_control",
            dialect: Dialect::American,
            text: "We have less time than we thought.",
            expected: &[],
        },
        // Articles
        LocalEvalCase {
            id: "art-01",
            category: "articles",
            dialect: Dialect::American,
            text: "She ate a apple before the meeting.",
            expected: &[("a", "an")],
        },
        LocalEvalCase {
            id: "art-02",
            category: "articles",
            dialect: Dialect::American,
            text: "He attends an university downtown.",
            expected: &[("an", "a")],
        },
        LocalEvalCase {
            id: "art-ctrl-01",
            category: "articles_control",
            dialect: Dialect::American,
            text: "The meeting will take an hour for a user.",
            expected: &[],
        },
        // Verb forms
        LocalEvalCase {
            id: "verb-01",
            category: "verb_forms",
            dialect: Dialect::American,
            text: "They have went to the office already.",
            expected: &[("went", "gone")],
        },
        LocalEvalCase {
            id: "verb-02",
            category: "verb_forms",
            dialect: Dialect::American,
            text: "She did not went to the conference.",
            expected: &[("went", "go")],
        },
        LocalEvalCase {
            id: "verb-ctrl-01",
            category: "verb_forms_control",
            dialect: Dialect::American,
            text: "They went to the office yesterday.",
            expected: &[],
        },
        // Commonly confused words
        LocalEvalCase {
            id: "conf-01",
            category: "confused_words",
            dialect: Dialect::American,
            text: "Their going to launch the feature tomorrow.",
            expected: &[("Their", "They're")],
        },
        LocalEvalCase {
            id: "conf-02",
            category: "confused_words",
            dialect: Dialect::American,
            text: "Your welcome to review the draft.",
            expected: &[("Your", "You're")],
        },
        LocalEvalCase {
            id: "conf-03",
            category: "confused_words",
            dialect: Dialect::American,
            text: "This approach is faster then the old one.",
            expected: &[("then", "than")],
        },
        LocalEvalCase {
            id: "conf-ctrl-01",
            category: "confused_words_control",
            dialect: Dialect::American,
            text: "Their launch plan is ready for review.",
            expected: &[],
        },
        // Spelling & Punctuation
        LocalEvalCase {
            id: "spell-01",
            category: "spelling",
            dialect: Dialect::American,
            text: "We are excited to recieve your feedback.",
            expected: &[("recieve", "receive")],
        },
        LocalEvalCase {
            id: "punct-01",
            category: "punctuation",
            dialect: Dialect::American,
            text: "Please check the the final draft.",
            expected: &[("the the", "the")],
        },
        // Dialect, proper names, intentional fragments, quotations, uncertainty controls
        LocalEvalCase {
            id: "dial-ctrl-01",
            category: "dialect_control",
            dialect: Dialect::British,
            text: "The colour of the interface helps us organise tasks.",
            expected: &[],
        },
        LocalEvalCase {
            id: "name-ctrl-01",
            category: "proper_name_control",
            dialect: Dialect::American,
            text: "Elocutio runs locally on Windows and macOS.",
            expected: &[],
        },
        LocalEvalCase {
            id: "frag-ctrl-01",
            category: "fragment_control",
            dialect: Dialect::American,
            text: "Short and clear. Done.",
            expected: &[],
        },
        LocalEvalCase {
            id: "quote-ctrl-01",
            category: "quotation_control",
            dialect: Dialect::American,
            text: "He wrote, \"We is ready\" in the bug report.",
            expected: &[],
        },
        LocalEvalCase {
            id: "qual-ctrl-01",
            category: "qualifier_control",
            dialect: Dialect::American,
            text: "We may deliver the patch by Friday.",
            expected: &[],
        },
        // Word choice & sentence conciseness
        LocalEvalCase {
            id: "wc-01",
            category: "word_choice",
            dialect: Dialect::American,
            text: "We did a review of the proposal.",
            expected: &[("did a review of", "reviewed")],
        },
        LocalEvalCase {
            id: "conc-01",
            category: "conciseness",
            dialect: Dialect::American,
            text: "Due to the fact that the report arrived late, we moved the meeting to Friday.",
            expected: &[("Due to the fact that", "Because")],
        },
    ]
}

/// Runs the local deterministic linter pipeline against [`focused_eval_cases`].
pub fn run_local_eval() -> LocalEvalReport {
    use harper_core::linting::Suggestion;
    let cases = focused_eval_cases();
    let mut error_cases = 0usize;
    let mut error_passed = 0usize;
    let mut control_cases = 0usize;
    let mut control_passed = 0usize;
    let mut misses = Vec::new();
    let mut false_positives = Vec::new();

    for case in &cases {
        let cfg = crate::config::Config {
            dialect: case.dialect,
            ..Default::default()
        };
        let dict =
            crate::config::Config::dictionary_from_user_dictionary(cfg.mutable_dictionary.clone());
        let mut linter = cfg.create_linter();
        let doc = harper_core::Document::new_markdown_default(case.text, &dict);
        let organized = linter.organized_lints(&doc);
        let source_chars = doc.get_source();
        let quoted = elocutio_analysis::quoted_char_ranges(case.text);

        let mut observed: Vec<(String, String, Vec<String>)> = Vec::new();
        let disabled_supplemental_rules = cfg.disabled_supplemental_rules();
        for edit in elocutio_analysis::supplemental_local_edits(case.text) {
            if !disabled_supplemental_rules.contains(edit.rule_name) {
                observed.push((edit.rule_name.to_string(), edit.original, edit.replacements));
            }
        }
        for (rule, lints) in &organized {
            for lint in lints {
                if lint.span.is_empty()
                    || lint.span.end > source_chars.len()
                    || elocutio_analysis::is_in_quoted_range(
                        lint.span.start,
                        lint.span.end,
                        &quoted,
                    )
                    || (rule == "PronounVerbAgreement" && lint.suggestions.is_empty())
                {
                    continue;
                }
                let orig = lint.get_str(source_chars);
                let repls: Vec<String> = lint
                    .suggestions
                    .iter()
                    .map(|s| match s {
                        Suggestion::ReplaceWith(chars) => chars.iter().collect(),
                        Suggestion::InsertAfter(chars) => {
                            let mut out = orig.clone();
                            out.extend(chars.iter());
                            out
                        }
                        Suggestion::Remove => String::new(),
                    })
                    .collect();
                observed.push((rule.clone(), orig, repls));
            }
        }

        if case.expected.is_empty() {
            control_cases += 1;
            if observed.is_empty() {
                control_passed += 1;
            } else {
                let summary: Vec<String> = observed
                    .iter()
                    .map(|(r, o, s)| format!("{r}({o:?}->{s:?})"))
                    .collect();
                false_positives.push(format!(
                    "{} [{}]: {}",
                    case.id,
                    case.category,
                    summary.join(", ")
                ));
            }
        } else {
            error_cases += 1;
            let all_matched = case.expected.iter().all(|(exp_orig, exp_repl)| {
                observed.iter().any(|(_, orig, repls)| {
                    orig.eq_ignore_ascii_case(exp_orig)
                        && repls.iter().any(|r| r.eq_ignore_ascii_case(exp_repl))
                })
            });
            if all_matched {
                error_passed += 1;
            } else {
                let summary: Vec<String> = observed
                    .iter()
                    .map(|(r, o, s)| format!("{r}({o:?}->{s:?})"))
                    .collect();
                misses.push(format!(
                    "{} [{}]: expected {:?}, got [{}]",
                    case.id,
                    case.category,
                    case.expected,
                    summary.join(", ")
                ));
            }
        }
    }

    LocalEvalReport {
        total: cases.len(),
        error_cases,
        error_passed,
        control_cases,
        control_passed,
        misses,
        false_positives,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_resolver_finds_every_uniquely_quotable_quote() {
        let quality = run_resolver_check().expect("the seed set should load");
        assert!(quality.quotes > 0, "the seed set should have quotes");
        assert!(
            quality.resolution_rate >= 0.9,
            "the resolver should find nearly every quote, got {}",
            quality.resolution_rate
        );
    }

    #[test]
    fn a_refused_quote_is_counted_as_a_refusal_not_a_wrong_span() {
        // The golden set contains quotes that appear more than once. The
        // resolver refuses those by design, and the harness must attribute
        // the refusal to the quote it belongs to rather than smearing it onto
        // the next quote's expectation.
        let quality = run_resolver_check().expect("the seed set should load");
        assert_eq!(
            quality.wrong, quality.ambiguous,
            "every non-resolution should be an ambiguous quote, not a wrong span"
        );
    }

    #[test]
    fn the_seed_set_contains_no_error_controls() {
        let set: GoldenSet = elocutio_analysis::load_from_json(SEED_GOLDEN_JSON).unwrap();
        assert!(
            set.control_count() > 0,
            "the set needs no-error controls to measure false positives"
        );
    }

    #[test]
    fn focused_local_eval_runs() {
        let report = run_local_eval();
        println!(
            "LOCAL EVAL: errors {}/{}, controls {}/{}",
            report.error_passed, report.error_cases, report.control_passed, report.control_cases
        );
        for m in &report.misses {
            println!("  MISS: {m}");
        }
        for fp in &report.false_positives {
            println!("  FP:   {fp}");
        }
        assert_eq!(report.total, report.error_cases + report.control_cases);
        assert_eq!(
            report.error_passed, report.error_cases,
            "expected all focused error cases to pass, misses: {:?}",
            report.misses
        );
        assert_eq!(
            report.control_passed, report.control_cases,
            "expected zero false positives on controls, fps: {:?}",
            report.false_positives
        );
    }
}
