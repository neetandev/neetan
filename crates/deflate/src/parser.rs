//! Choice of literals and matches with lazy evaluation.

use alloc::vec::Vec;

use crate::{
    format::MINIMUM_MATCH_LENGTH,
    match_finder::{Match, MatchFinder},
    symbols::Token,
};

/// Number of chain positions that the search at a new position compares.
const SEARCH_DEPTH: usize = 32;

/// Number of chain positions that the search for a better match compares.
const LAZY_SEARCH_DEPTH: usize = SEARCH_DEPTH / 2;

/// Additional score that a match needs for each literal in front of it after the first one.
const LITERAL_SCORE: usize = 2;

/// Number of following positions that can replace a match.
const LAZY_POSITIONS: usize = 2;

/// The search runs once for each position. All searched positions are inside the shortest match.
const _: () = assert!(LAZY_POSITIONS < MINIMUM_MATCH_LENGTH);

/// Returns the value of a match in units of half a byte. A distance with one more bit costs one
/// bit in the stream, and literals often have codes shorter than a byte.
fn score(entry: Match) -> usize {
    2 * entry.length + 16 - entry.distance.ilog2() as usize
}

/// Replaces `tokens` with tokens for the bytes of `text` from `start` on.
pub(crate) fn parse(finder: &mut MatchFinder, text: &[u8], start: usize, tokens: &mut Vec<Token>) {
    tokens.clear();
    let mut index = start;
    while index < text.len() {
        let Some(found) = finder.find(text, index, MINIMUM_MATCH_LENGTH - 1, SEARCH_DEPTH) else {
            tokens.push(Token::LITERAL);
            index += 1;
            continue;
        };

        // A better match at one of the next positions turns the bytes in front of it to literals.
        let mut best = found;
        let mut step = 1;
        while step <= LAZY_POSITIONS && index + step < text.len() {
            let minimum_length = best.length + step - 2;
            let minimum_score = score(best) + (step - 1) * LITERAL_SCORE;
            match finder.find(text, index + step, minimum_length, LAZY_SEARCH_DEPTH) {
                Some(next) if score(next) > minimum_score => {
                    tokens.extend([Token::LITERAL; LAZY_POSITIONS].iter().take(step));
                    index += step;
                    best = next;
                    step = 1;
                }
                Some(_) | None => step += 1,
            }
        }

        tokens.push(Token {
            length: best.length as u16,
            distance: best.distance as u16,
        });
        let end = index + best.length;
        for inserted in index + step..end {
            finder.insert(text, inserted);
        }
        index = end;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_data::{Random, fibonacci_word};

    /// Parses a text of one chunk and checks that the tokens give the text.
    fn parse_text(text: &[u8]) -> Vec<Token> {
        let mut finder = MatchFinder::default();
        finder.start_text(text.len());
        finder.start_chunk(0, text.len());
        let mut tokens = Vec::new();
        parse(&mut finder, text, 0, &mut tokens);
        let mut output: Vec<u8> = Vec::new();
        for token in &tokens {
            if token.distance == 0 {
                assert_eq!(token.length, 1);
                output.push(text[output.len()]);
            } else {
                for _ in 0..token.length {
                    output.push(output[output.len() - usize::from(token.distance)]);
                }
            }
        }
        assert_eq!(output, text);
        tokens
    }

    #[test]
    fn tokens_give_the_text() {
        let mut random = Random::new(1);
        for alphabet in [1, 2, 5, 256] {
            for length in (0..30).chain([5000]) {
                parse_text(&random.bytes(length, alphabet));
            }
        }
        parse_text(&fibonacci_word(5000));
    }

    #[test]
    fn better_match_at_the_next_positions() {
        // The match of "abcd" gives way to the longer match one or two positions later.
        for (text, literals) in [
            (&b"abcd+bcdefghij.abcdefghij!"[..], 1),
            (b"abcd+cdefghijk.abcdefghijk!", 2),
        ] {
            let tokens = parse_text(text);
            let index = tokens.len() - 2;
            assert_eq!(
                (tokens[index].length, tokens[index].distance),
                (9, 10 + literals as u16)
            );
            assert_eq!(
                tokens[index - literals..index],
                [Token::LITERAL; 2][..literals]
            );
            let start: usize = tokens[..index]
                .iter()
                .map(|token| usize::from(token.length))
                .sum();
            assert_eq!(start, 15 + literals);
        }
    }

    #[test]
    fn far_match_needs_more_length() {
        let near = Match {
            length: 5,
            distance: 4,
        };
        let far = |length| Match {
            length,
            distance: 30000,
        };
        assert!(score(far(6)) < score(near));
        assert!(score(far(12)) > score(near));
    }
}
