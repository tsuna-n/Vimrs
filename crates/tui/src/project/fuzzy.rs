//! Unicode-aware fuzzy path matcher and scorer for project file search.

const MAX_DP_QUERY: usize = 128;
const MAX_DP_CANDIDATE: usize = 512;
const NEG_INF: i32 = i32::MIN / 4;

const BASE_MATCH: i32 = 10;
const CONSECUTIVE_BONUS: i32 = 15;
const BOUNDARY_BONUS: i32 = 20;
const FILENAME_BONUS: i32 = 12;
const EXACT_CASE_BONUS: i32 = 2;
const GAP_PENALTY: i32 = 1;
const EXACT_BASENAME_BONUS: i32 = 60;
const EXACT_PATH_BONUS: i32 = 100;
const WHOLE_QUERY_BONUS: i32 = 8;

/// Scores how well `query` fuzzy-matches relative `candidate` path.
///
/// Returns `Some(score)` where higher scores indicate better matches, or `None` if `candidate`
/// does not match `query`. Multi-word queries try a single-query subsequence match first and
/// fall back to requiring every whitespace-separated term to match.
pub(crate) fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }

    if let Some(score) = score_single(query, candidate) {
        return Some(score.saturating_add(WHOLE_QUERY_BONUS));
    }

    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut total = 0i32;
    for term in trimmed.split_whitespace() {
        total = total.saturating_add(score_single(term, candidate)?);
    }
    Some(total)
}

#[derive(Clone, Copy)]
struct CharPair {
    orig: char,
    lower: char,
}

fn to_pairs(s: &str) -> Vec<CharPair> {
    s.chars()
        .map(|orig| CharPair {
            orig,
            lower: orig.to_lowercase().next().unwrap_or(orig),
        })
        .collect()
}

fn is_subsequence(query: &[CharPair], candidate: &[CharPair]) -> bool {
    let mut qi = 0;
    for c in candidate {
        if qi < query.len() && c.lower == query[qi].lower {
            qi += 1;
            if qi == query.len() {
                return true;
            }
        }
    }
    qi == query.len()
}

fn is_separator(c: char) -> bool {
    matches!(c, '/' | '_' | '-' | '.' | ' ')
}

fn score_single(query: &str, candidate: &str) -> Option<i32> {
    let q = to_pairs(query);
    let c = to_pairs(candidate);
    if q.is_empty() || q.len() > c.len() || !is_subsequence(&q, &c) {
        return None;
    }

    let basename_start = c
        .iter()
        .rposition(|ch| ch.orig == '/')
        .map_or(0, |idx| idx + 1);

    let mut score = if q.len() <= MAX_DP_QUERY && c.len() <= MAX_DP_CANDIDATE {
        score_dp(&q, &c, basename_start)
    } else {
        score_greedy(&q, &c, basename_start)
    };

    if q.len() == c.len() && q.iter().zip(&c).all(|(a, b)| a.lower == b.lower) {
        score = score.saturating_add(EXACT_PATH_BONUS);
    } else {
        let basename = &c[basename_start..];
        if q.len() == basename.len() && q.iter().zip(basename).all(|(a, b)| a.lower == b.lower) {
            score = score.saturating_add(EXACT_BASENAME_BONUS);
        }
    }

    Some(score)
}

fn compute_boundaries(c: &[CharPair]) -> Vec<bool> {
    let mut boundaries = vec![false; c.len()];
    for (idx, ch) in c.iter().enumerate() {
        boundaries[idx] = if idx == 0 {
            true
        } else {
            let prev = c[idx - 1].orig;
            is_separator(prev) || (prev.is_lowercase() && ch.orig.is_uppercase())
        };
    }
    boundaries
}

fn char_bonus(
    q_ch: CharPair,
    c_ch: CharPair,
    c_idx: usize,
    basename_start: usize,
    is_boundary: bool,
) -> i32 {
    let mut bonus = BASE_MATCH;
    if is_boundary {
        bonus += BOUNDARY_BONUS;
    }
    if c_idx >= basename_start {
        bonus += FILENAME_BONUS;
    }
    if q_ch.orig == c_ch.orig {
        bonus += EXACT_CASE_BONUS;
    }
    bonus
}

fn score_dp(q: &[CharPair], c: &[CharPair], basename_start: usize) -> i32 {
    let n = c.len();
    let boundaries = compute_boundaries(c);

    let mut prev_match = vec![NEG_INF; n];
    let mut prev_gap = vec![NEG_INF; n];

    // Row 0: match first query character.
    for j in 0..n {
        if c[j].lower == q[0].lower {
            let lead_penalty = i32::try_from(j.min(24)).unwrap_or(24);
            prev_match[j] = char_bonus(q[0], c[j], j, basename_start, boundaries[j]) - lead_penalty;
        }
        prev_gap[j] = if j == 0 {
            prev_match[0]
        } else {
            let carried = if prev_gap[j - 1] > NEG_INF {
                prev_gap[j - 1] - GAP_PENALTY
            } else {
                NEG_INF
            };
            prev_match[j].max(carried)
        };
    }

    let mut curr_match = vec![NEG_INF; n];
    let mut curr_gap = vec![NEG_INF; n];

    for (i, &q_ch) in q.iter().enumerate().skip(1) {
        curr_match.fill(NEG_INF);
        curr_gap.fill(NEG_INF);

        for j in i..n {
            if c[j].lower == q_ch.lower {
                let mut best_prev = NEG_INF;
                if prev_match[j - 1] > NEG_INF {
                    best_prev = best_prev.max(prev_match[j - 1] + CONSECUTIVE_BONUS);
                }
                if j >= 2 && prev_gap[j - 2] > NEG_INF {
                    best_prev = best_prev.max(prev_gap[j - 2] - GAP_PENALTY);
                }
                if best_prev > NEG_INF {
                    curr_match[j] =
                        best_prev + char_bonus(q_ch, c[j], j, basename_start, boundaries[j]);
                }
            }
            let carried = if curr_gap[j - 1] > NEG_INF {
                curr_gap[j - 1] - GAP_PENALTY
            } else {
                NEG_INF
            };
            curr_gap[j] = curr_match[j].max(carried);
        }

        std::mem::swap(&mut prev_match, &mut curr_match);
        std::mem::swap(&mut prev_gap, &mut curr_gap);
    }

    prev_match.into_iter().max().unwrap_or(0)
}

fn score_greedy(q: &[CharPair], c: &[CharPair], basename_start: usize) -> i32 {
    let boundaries = compute_boundaries(c);
    let mut qi = 0;
    let mut prev_pos: Option<usize> = None;
    let mut score = 0i32;

    for (j, &c_ch) in c.iter().enumerate() {
        if qi < q.len() && c_ch.lower == q[qi].lower {
            score = score.saturating_add(char_bonus(q[qi], c_ch, j, basename_start, boundaries[j]));
            if let Some(prev) = prev_pos {
                if j == prev + 1 {
                    score = score.saturating_add(CONSECUTIVE_BONUS);
                } else {
                    let gap = i32::try_from((j - prev - 1).min(32)).unwrap_or(32);
                    score = score.saturating_sub(gap * GAP_PENALTY);
                }
            }
            prev_pos = Some(j);
            qi += 1;
            if qi == q.len() {
                break;
            }
        }
    }

    score
}
