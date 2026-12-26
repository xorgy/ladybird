/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What samples of the running script add up to (see `interpreter::sampling`): which functions it ran in, and where.

use std::collections::HashMap;

/// How many functions a report names.
const FUNCTIONS_TOLD: usize = 5;
/// How many of the callers of a function a line names.
const CALLERS_TOLD: usize = 3;
/// The most of a name or of a URL that a line holds: its end, which tells scripts of one site apart.
const MAX_TEXT: usize = 96;

/// Where a frame is: its function, by name and by where that is, and the position in it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Place {
    pub function: String,
    pub url: String,
    pub line: u32,
    pub column: u32,
}

#[derive(Default)]
struct Function {
    /// The samples it ran in, and those that it was anywhere on the stack in.
    running: usize,
    on_stack: usize,
    late_ns: i64,
    /// Where it was as it ran, and how often, and the callers it had there last.
    positions: HashMap<(u32, u32), usize>,
    callers: Vec<Place>,
}

/// The samples taken since the last report.
#[derive(Default)]
pub struct Samples {
    count: usize,
    functions: HashMap<(String, String), Function>,
}

/// The end of `text`, in one word.
pub fn told(text: &str) -> String {
    let skipped = text.chars().count().saturating_sub(MAX_TEXT);
    let end: String = text
        .chars()
        .skip(skipped)
        .map(|character| {
            if character.is_whitespace() || character.is_control() {
                '_'
            } else {
                character
            }
        })
        .collect();
    match (end.is_empty(), skipped) {
        (true, _) => "-".into(),
        (false, 0) => end,
        (false, _) => format!("..{end}"),
    }
}

impl Place {
    fn told(&self) -> String {
        format!("{}@{}:{}", self.function, self.line, self.column)
    }
}

impl Samples {
    pub fn add(&mut self, frames: &[Place], late_ns: i64) {
        self.count += 1;
        let Some((running, callers)) = frames.split_first() else {
            return;
        };
        let mut seen: Vec<(&str, &str)> = Vec::new();
        for frame in frames {
            // NB: A function that recurses counts once.
            if seen.contains(&(&frame.function, &frame.url)) {
                continue;
            }
            seen.push((&frame.function, &frame.url));
            self.functions
                .entry((frame.function.clone(), frame.url.clone()))
                .or_default()
                .on_stack += 1;
        }
        let function = self
            .functions
            .get_mut(&(running.function.clone(), running.url.clone()))
            .expect("every frame was counted");
        function.running += 1;
        function.late_ns += late_ns;
        *function.positions.entry((running.line, running.column)).or_default() += 1;
        function.callers = callers.iter().take(CALLERS_TOLD).cloned().collect();
    }

    pub fn count(&self) -> usize {
        self.count
    }

    /// The functions that ran in the most samples, a line each.
    pub fn report(&self) -> Vec<String> {
        self.report_of(FUNCTIONS_TOLD)
    }

    fn report_of(&self, most: usize) -> Vec<String> {
        let mut functions: Vec<_> = self
            .functions
            .iter()
            .filter(|(_, function)| function.running > 0)
            .collect();
        functions.sort_by(|(a_key, a), (b_key, b)| {
            (b.running, b.on_stack)
                .cmp(&(a.running, a.on_stack))
                .then_with(|| a_key.cmp(b_key))
        });
        functions
            .into_iter()
            .take(most)
            .map(|((name, url), function)| {
                let ((line, column), at) = function
                    .positions
                    .iter()
                    .max_by_key(|(position, count)| (**count, core::cmp::Reverse(**position)))
                    .map(|(position, count)| (*position, *count))
                    .expect("a function that ran was somewhere");
                let callers: Vec<String> = function.callers.iter().map(Place::told).collect();
                format!(
                    "N={} OF={} ON_STACK={} LATE_MS={} FN={name} AT={line}:{column} AT_N={at} URL={url} BY={}",
                    function.running,
                    self.count,
                    function.on_stack,
                    function.late_ns / 1_000_000,
                    if callers.is_empty() {
                        "-".into()
                    } else {
                        callers.join("<")
                    },
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(function: &str, line: u32) -> Place {
        Place {
            function: function.into(),
            url: "a.js".into(),
            line,
            column: 1,
        }
    }

    #[test]
    fn a_report_names_what_ran_most_with_its_callers() {
        let mut samples = Samples::default();
        for line in [7, 7, 8] {
            samples.add(&[place("slow", line), place("map", 2), place("main", 1)], 5_000_000);
        }
        // Recursion counts once, and a sample without script counts for the whole alone.
        samples.add(&[place("map", 3), place("map", 2), place("main", 1)], 0);
        samples.add(&[], 0);
        assert_eq!(
            samples.report_of(1),
            ["N=3 OF=5 ON_STACK=3 LATE_MS=15 FN=slow AT=7:1 AT_N=2 URL=a.js BY=map@2:1<main@1:1"]
        );
        assert_eq!(
            samples.report()[1..],
            ["N=1 OF=5 ON_STACK=4 LATE_MS=0 FN=map AT=3:1 AT_N=1 URL=a.js BY=map@2:1<main@1:1"]
        );
        assert!(Samples::default().report().is_empty());
    }

    #[test]
    fn a_line_holds_one_word_of_bounded_length_for_each() {
        assert_eq!(told(""), "-");
        assert_eq!(told("get a\nb"), "get_a_b");
        let long = told(&"x".repeat(500));
        assert!(long.starts_with("..x") && long.chars().count() == MAX_TEXT + 2);
    }
}
