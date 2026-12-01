//! Exact longest common block for repeated native source keys. A suffix
//! automaton indexes the source once; scanning the target finds every longest
//! matching suffix and its earliest occurrence in the source.

use std::collections::BTreeMap;

#[derive(Clone, Default)]
struct State<'a> {
    length: usize,
    first_end: usize,
    suffix: Option<usize>,
    next: BTreeMap<Option<&'a str>, usize>,
}

/// Append one symbol to the source index. Splitting a state preserves its
/// earliest end position: the shorter suffix already ended there.
fn append<'a>(states: &mut Vec<State<'a>>, last: usize, key: Option<&'a str>, end: usize) -> usize {
    let current = states.len();
    states.push(State {
        length: states[last].length + 1,
        first_end: end,
        suffix: Some(0),
        next: BTreeMap::new(),
    });
    let mut suffix = Some(last);
    while let Some(s) = suffix {
        if let Some(&next) = states[s].next.get(&key) {
            let length = states[s].length + 1;
            if length == states[next].length {
                states[current].suffix = Some(next);
            } else {
                let split = states.len();
                let mut shorter = states[next].clone();
                shorter.length = length;
                states.push(shorter);
                while let Some(s) = suffix {
                    if states[s].next.get(&key) != Some(&next) {
                        break;
                    }
                    states[s].next.insert(key, split);
                    suffix = states[s].suffix;
                }
                states[current].suffix = Some(split);
                states[next].suffix = Some(split);
            }
            break;
        }
        states[s].next.insert(key, current);
        suffix = states[s].suffix;
    }
    current
}

/// Returns (source start, target start, length), breaking ties in that order.
/// Claimed source slots enter the index as a separator no target key can match;
/// claimed target slots terminate the current suffix.
pub(super) fn longest_block(
    source: &[&str],
    target: &[&str],
    used_source: &[bool],
    used_target: &[bool],
) -> (usize, usize, usize) {
    let mut states = vec![State::default()];
    let mut last = 0;
    for (i, &key) in source.iter().enumerate() {
        last = append(&mut states, last, (!used_source[i]).then_some(key), i);
    }

    let (mut state, mut length) = (0, 0);
    let mut best = (0, 0, 0);
    for (i, &key) in target.iter().enumerate() {
        if used_target[i] {
            (state, length) = (0, 0);
            continue;
        }
        loop {
            if let Some(&next) = states[state].next.get(&Some(key)) {
                state = next;
                length += 1;
                let a = states[state].first_end + 1 - length;
                let b = i + 1 - length;
                if length > best.2 || (length == best.2 && (a, b) < (best.0, best.1)) {
                    best = (a, b, length);
                }
                break;
            }
            let Some(shorter) = states[state].suffix else {
                // The current key does not occur anywhere in the source.
                break;
            };
            state = shorter;
            length = states[state].length;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_matches_exhaustive_search_with_repeats_ties_and_barriers() {
        // Every pair of five-key operands over {a, b, claimed slot}.
        let operands: Vec<_> = (0..3_usize.pow(5))
            .map(|mut code| {
                let mut keys = Vec::new();
                let mut used = Vec::new();
                for _ in 0..5 {
                    keys.push(if code % 3 == 0 { "b" } else { "a" });
                    used.push(code % 3 == 2);
                    code /= 3;
                }
                (keys, used)
            })
            .collect();
        for (source, used_source) in &operands {
            for (target, used_target) in &operands {
                let mut expected = (0, 0, 0);
                for a in 0..source.len() {
                    for b in 0..target.len() {
                        let length = (0..(source.len() - a).min(target.len() - b))
                            .take_while(|&n| {
                                !used_source[a + n]
                                    && !used_target[b + n]
                                    && source[a + n] == target[b + n]
                            })
                            .count();
                        if length > expected.2 {
                            expected = (a, b, length);
                        }
                    }
                }
                assert_eq!(
                    longest_block(source, target, used_source, used_target),
                    expected
                );
            }
        }
    }
}
