//! Property-based tests comparing [`vimrs_core::Buffer`] against an independent naive
//! reference model over ASCII, Thai combining vowels/tone marks, and multi-codepoint emoji.

use proptest::prelude::*;
use vimrs::core::grapheme::grapheme_count;
use vimrs::core::{Buffer, BufferId, CoreError, Edit, Position, Range, Transaction};

/// Curated alphabet of single Unicode extended grapheme clusters covering ASCII,
/// Thai consonants + combining vowels/tone marks, and multi-codepoint emoji
/// (ZWJ family, regional flag, skin-tone modifier, variation selector).
///
/// Every atom is a complete grapheme cluster that never merges with adjacent atoms,
/// enabling an independent reference model with zero reliance on `vimrs_core`.
const GRAPHEME_ATOMS: &[&str] = &[
    // ASCII
    "a",
    "b",
    "Z",
    "0",
    " ",
    "\t",
    ".",
    "-",
    // Thai base consonants & standalone leading vowel
    "ส",
    "ว",
    "ค",
    "ร",
    "ห",
    "ญ",
    "ง",
    "แ",
    // Thai combining vowels & tone marks (single extended grapheme clusters)
    "วั",
    "ดี",
    "ผู้",
    "น้ำ",
    "ข็",
    "ก้",
    "ที่",
    "ญิ",
    // Multi-codepoint emoji
    "👨‍👩‍👧‍👦",
    "🇹🇭",
    "👍🏽",
    "❤️",
    "🦀",
];

/// A flat token in the naive reference document: either a grapheme atom index or `\n`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Token {
    Atom(usize),
    Newline,
}

impl Token {
    fn as_str(self) -> &'static str {
        match self {
            Self::Atom(idx) => GRAPHEME_ATOMS[idx],
            Self::Newline => "\n",
        }
    }
}

#[derive(Clone, Debug)]
struct ModelUndoNode {
    tokens: Vec<Token>,
    parent: Option<usize>,
    active_child: Option<usize>,
    cursor_before: Position,
    cursor_after: Position,
}

/// Completely independent naive reference model of a text buffer + branching undo tree.
#[derive(Clone, Debug)]
struct NaiveBufferModel {
    tokens: Vec<Token>,
    nodes: Vec<ModelUndoNode>,
    current_node: usize,
    saved_node: usize,
}

impl NaiveBufferModel {
    fn from_tokens(tokens: Vec<Token>) -> Self {
        let root = ModelUndoNode {
            tokens: tokens.clone(),
            parent: None,
            active_child: None,
            cursor_before: Position::zero(),
            cursor_after: Position::zero(),
        };
        Self {
            tokens,
            nodes: vec![root],
            current_node: 0,
            saved_node: 0,
        }
    }

    fn text(&self) -> String {
        let mut out = String::new();
        for &tok in &self.tokens {
            out.push_str(tok.as_str());
        }
        out
    }

    fn lines(&self) -> Vec<Vec<usize>> {
        let mut lines = vec![Vec::new()];
        for &tok in &self.tokens {
            match tok {
                Token::Atom(idx) => {
                    if let Some(last) = lines.last_mut() {
                        last.push(idx);
                    }
                }
                Token::Newline => lines.push(Vec::new()),
            }
        }
        lines
    }

    fn len_lines(&self) -> usize {
        self.tokens.iter().filter(|&&t| t == Token::Newline).count() + 1
    }

    fn line_text(&self, line: usize) -> String {
        let lines = self.lines();
        lines[line].iter().map(|&idx| GRAPHEME_ATOMS[idx]).collect()
    }

    fn line_grapheme_len(&self, line: usize) -> usize {
        self.lines()[line].len()
    }

    fn grapheme_at(&self, pos: Position) -> Option<String> {
        let lines = self.lines();
        lines
            .get(pos.line)
            .and_then(|l| l.get(pos.col_grapheme))
            .map(|&idx| GRAPHEME_ATOMS[idx].to_owned())
    }

    fn pos_to_token_idx(&self, pos: Position) -> usize {
        let mut cur_line = 0usize;
        let mut cur_col = 0usize;
        for (i, &tok) in self.tokens.iter().enumerate() {
            if cur_line == pos.line && cur_col == pos.col_grapheme {
                return i;
            }
            match tok {
                Token::Newline => {
                    cur_line += 1;
                    cur_col = 0;
                }
                Token::Atom(_) => {
                    cur_col += 1;
                }
            }
        }
        self.tokens.len()
    }

    fn token_idx_to_pos(&self, idx: usize) -> Position {
        let clamped = idx.min(self.tokens.len());
        let mut line = 0usize;
        let mut col = 0usize;
        for &tok in &self.tokens[..clamped] {
            match tok {
                Token::Newline => {
                    line += 1;
                    col = 0;
                }
                Token::Atom(_) => {
                    col += 1;
                }
            }
        }
        Position::new(line, col)
    }

    fn pos_to_byte(&self, pos: Position) -> usize {
        let idx = self.pos_to_token_idx(pos);
        self.tokens[..idx].iter().map(|t| t.as_str().len()).sum()
    }

    fn pos_to_char(&self, pos: Position) -> usize {
        let idx = self.pos_to_token_idx(pos);
        self.tokens[..idx]
            .iter()
            .map(|t| t.as_str().chars().count())
            .sum()
    }

    fn slice_range(&self, range: Range) -> String {
        let norm = range.normalized();
        let start = self.pos_to_token_idx(norm.start);
        let end = self.pos_to_token_idx(norm.end);
        self.tokens[start..end].iter().map(|t| t.as_str()).collect()
    }

    fn apply_edits(
        &mut self,
        edits: &[(usize, usize, Vec<Token>)],
        cursor_before: Position,
        cursor_after: Position,
    ) {
        let mut sorted = edits.to_vec();
        sorted.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        for (start, end, replacement) in sorted {
            self.tokens.splice(start..end, replacement);
        }
        let new_id = self.nodes.len();
        self.nodes.push(ModelUndoNode {
            tokens: self.tokens.clone(),
            parent: Some(self.current_node),
            active_child: None,
            cursor_before,
            cursor_after,
        });
        self.nodes[self.current_node].active_child = Some(new_id);
        self.current_node = new_id;
    }

    fn undo(&mut self) -> Option<Position> {
        let parent = self.nodes[self.current_node].parent?;
        let restored = self.nodes[self.current_node].cursor_before;
        self.current_node = parent;
        self.tokens = self.nodes[parent].tokens.clone();
        Some(restored)
    }

    fn redo(&mut self) -> Option<Position> {
        let child = self.nodes[self.current_node].active_child?;
        self.current_node = child;
        self.tokens = self.nodes[child].tokens.clone();
        Some(self.nodes[child].cursor_after)
    }

    fn mark_saved(&mut self) {
        self.saved_node = self.current_node;
    }

    fn is_dirty(&self) -> bool {
        self.current_node != self.saved_node
    }

    fn can_undo(&self) -> bool {
        self.nodes[self.current_node].parent.is_some()
    }

    fn can_redo(&self) -> bool {
        self.nodes[self.current_node].active_child.is_some()
    }
}

fn tokens_to_string(tokens: &[Token]) -> String {
    let mut s = String::new();
    for &t in tokens {
        s.push_str(t.as_str());
    }
    s
}

/// Symbolic random operation generated by `proptest` and grounded against current buffer length.
#[derive(Clone, Debug)]
enum BufferOp {
    Insert {
        pos_seed: usize,
        text: Vec<Token>,
    },
    Delete {
        a_seed: usize,
        b_seed: usize,
    },
    Replace {
        a_seed: usize,
        b_seed: usize,
        text: Vec<Token>,
    },
    MultiEdit {
        cut_seeds: Vec<usize>,
        replacements: Vec<Vec<Token>>,
        reverse_order: bool,
    },
    Undo,
    Redo,
    MarkSaved,
}

fn arb_token() -> impl Strategy<Value = Token> {
    prop_oneof![
        8 => (0..GRAPHEME_ATOMS.len()).prop_map(Token::Atom),
        2 => Just(Token::Newline),
    ]
}

fn arb_tokens(min: usize, max: usize) -> impl Strategy<Value = Vec<Token>> {
    prop::collection::vec(arb_token(), min..=max)
}

fn arb_op() -> impl Strategy<Value = BufferOp> {
    prop_oneof![
        4 => (any::<usize>(), arb_tokens(1, 8))
            .prop_map(|(pos_seed, text)| BufferOp::Insert { pos_seed, text }),
        3 => (any::<usize>(), any::<usize>())
            .prop_map(|(a_seed, b_seed)| BufferOp::Delete { a_seed, b_seed }),
        3 => (any::<usize>(), any::<usize>(), arb_tokens(0, 6))
            .prop_map(|(a_seed, b_seed, text)| BufferOp::Replace { a_seed, b_seed, text }),
        2 => (
            prop::collection::vec(any::<usize>(), 4..=8),
            prop::collection::vec(arb_tokens(0, 4), 2..=4),
            any::<bool>(),
        )
            .prop_map(|(cut_seeds, replacements, reverse_order)| BufferOp::MultiEdit {
                cut_seeds,
                replacements,
                reverse_order,
            }),
        3 => Just(BufferOp::Undo),
        2 => Just(BufferOp::Redo),
        1 => Just(BufferOp::MarkSaved),
    ]
}

fn assert_matches_model(buf: &Buffer, model: &NaiveBufferModel) {
    let expected_text = model.text();
    assert_eq!(buf.text(), expected_text, "full text mismatch");
    assert_eq!(buf.len_lines(), model.len_lines(), "line count mismatch");
    assert_eq!(buf.len_bytes(), expected_text.len(), "byte len mismatch");
    assert_eq!(
        buf.len_chars(),
        expected_text.chars().count(),
        "char len mismatch"
    );
    assert_eq!(
        buf.is_empty(),
        expected_text.is_empty(),
        "is_empty mismatch"
    );
    assert_eq!(buf.is_dirty(), model.is_dirty(), "is_dirty mismatch");
    assert_eq!(buf.can_undo(), model.can_undo(), "can_undo mismatch");
    assert_eq!(buf.can_redo(), model.can_redo(), "can_redo mismatch");

    for line in 0..model.len_lines() {
        assert_eq!(
            buf.line_text(line),
            Some(model.line_text(line)),
            "line_text({line}) mismatch"
        );
        let grapheme_len = model.line_grapheme_len(line);
        assert_eq!(
            buf.line_grapheme_len(line),
            grapheme_len,
            "line_grapheme_len({line}) mismatch"
        );

        // Verify pos_to_byte / byte_to_pos round-trip at every grapheme boundary on the line.
        for col in 0..=grapheme_len {
            let pos = Position::new(line, col);
            let expected_byte = model.pos_to_byte(pos);
            assert_eq!(
                buf.pos_to_byte(pos),
                expected_byte,
                "pos_to_byte({pos:?}) mismatch"
            );
            assert_eq!(
                buf.byte_to_pos(expected_byte),
                pos,
                "byte_to_pos({expected_byte}) round-trip mismatch"
            );
            assert_eq!(
                buf.grapheme_at(pos),
                model.grapheme_at(pos),
                "grapheme_at({pos:?}) mismatch"
            );
        }
    }
}

fn apply_op(buf: &mut Buffer, model: &mut NaiveBufferModel, op: &BufferOp) {
    let len = model.tokens.len();
    match op {
        BufferOp::Insert { pos_seed, text } => {
            let idx = pos_seed % (len + 1);
            let pos = model.token_idx_to_pos(idx);
            let s = tokens_to_string(text);
            model.apply_edits(&[(idx, idx, text.clone())], pos, pos);
            let after_pos = model.token_idx_to_pos(idx + text.len());
            // Update model's recorded cursor_after to match the transaction we pass.
            let cur_node = model.current_node;
            model.nodes[cur_node].cursor_after = after_pos;

            let tx = Transaction::single(Edit::insert(pos, s), pos, after_pos);
            let res = buf.apply(tx).expect("valid insert must succeed");
            assert_eq!(res, after_pos);
        }
        BufferOp::Delete { a_seed, b_seed } => {
            if len == 0 {
                return;
            }
            let a = a_seed % len;
            let b = (b_seed % len) + 1;
            let (start_idx, end_idx) = if a < b {
                (a, b)
            } else if b < a {
                (b, a)
            } else {
                (a, (a + 1).min(len))
            };
            if start_idx == end_idx {
                return;
            }
            let start = model.token_idx_to_pos(start_idx);
            let end = model.token_idx_to_pos(end_idx);
            assert_eq!(
                buf.slice_range(Range::new(start, end)),
                model.slice_range(Range::new(start, end))
            );
            let tx = Transaction::single(Edit::delete(Range::new(start, end)), end, start);
            model.apply_edits(&[(start_idx, end_idx, Vec::new())], end, start);
            let res = buf.apply(tx).expect("valid delete must succeed");
            assert_eq!(res, start);
        }
        BufferOp::Replace {
            a_seed,
            b_seed,
            text,
        } => {
            let mut a = a_seed % (len + 1);
            let mut b = b_seed % (len + 1);
            if a > b {
                std::mem::swap(&mut a, &mut b);
            }
            if a == b && text.is_empty() {
                return;
            }
            let start = model.token_idx_to_pos(a);
            let end = model.token_idx_to_pos(b);
            let s = tokens_to_string(text);
            model.apply_edits(&[(a, b, text.clone())], start, start);
            let after_pos = model.token_idx_to_pos(a + text.len());
            let cur_node = model.current_node;
            model.nodes[cur_node].cursor_after = after_pos;

            let tx =
                Transaction::single(Edit::replace(Range::new(start, end), s), start, after_pos);
            let res = buf.apply(tx).expect("valid replace must succeed");
            assert_eq!(res, after_pos);
        }
        BufferOp::MultiEdit {
            cut_seeds,
            replacements,
            reverse_order,
        } => {
            if len < 4 {
                return;
            }
            // Build strictly separated non-overlapping ranges [s_i, e_i) with e_i < s_{i+1}.
            let mut points: Vec<usize> = cut_seeds.iter().map(|s| s % (len + 1)).collect();
            points.sort_unstable();
            points.dedup();

            let mut model_edits = Vec::new();
            let mut buf_edits = Vec::new();
            let mut rep_iter = replacements.iter();
            let mut i = 0;
            while i + 1 < points.len() {
                let Some(rep) = rep_iter.next() else {
                    break;
                };
                let s_idx = points[i];
                let e_idx = points[i + 1];
                // Advance by 2 so next range starts strictly after e_idx (when possible).
                i += 2;
                if s_idx == e_idx && rep.is_empty() {
                    continue;
                }
                let start = model.token_idx_to_pos(s_idx);
                let end = model.token_idx_to_pos(e_idx);
                model_edits.push((s_idx, e_idx, rep.clone()));
                buf_edits.push(Edit::replace(Range::new(start, end), tokens_to_string(rep)));
                // Skip one point if it equals e_idx to keep strict separation.
                while i < points.len() && points[i] == e_idx {
                    i += 1;
                }
            }
            if buf_edits.is_empty() {
                return;
            }
            if *reverse_order {
                buf_edits.reverse();
            }
            let cursor_before = Position::zero();
            model.apply_edits(&model_edits, cursor_before, cursor_before);
            let cursor_after = model.token_idx_to_pos(model.tokens.len());
            let cur_node = model.current_node;
            model.nodes[cur_node].cursor_after = cursor_after;

            let tx = Transaction::new(buf_edits, cursor_before, cursor_after);
            let res = buf
                .apply(tx)
                .expect("valid multi-edit transaction must succeed");
            assert_eq!(res, cursor_after);
        }
        BufferOp::Undo => {
            let expected = model.undo();
            let actual = buf.undo();
            assert_eq!(actual, expected, "undo cursor return mismatch");
        }
        BufferOp::Redo => {
            let expected = model.redo();
            let actual = buf.redo();
            assert_eq!(actual, expected, "redo cursor return mismatch");
        }
        BufferOp::MarkSaved => {
            model.mark_saved();
            buf.mark_saved();
        }
    }
}

#[test]
fn grapheme_atoms_are_single_non_merging_clusters() {
    for &atom in GRAPHEME_ATOMS {
        assert_eq!(
            grapheme_count(atom),
            1,
            "atom {atom:?} must be exactly 1 extended grapheme cluster"
        );
    }
    for &a in GRAPHEME_ATOMS {
        for &b in GRAPHEME_ATOMS {
            let combined = format!("{a}{b}");
            assert_eq!(
                grapheme_count(&combined),
                2,
                "atoms {a:?} + {b:?} unexpectedly merged into fewer than 2 clusters"
            );
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn prop_random_edit_undo_redo_matches_reference_model(
        initial in arb_tokens(0, 24),
        ops in prop::collection::vec(arb_op(), 1..=50),
    ) {
        let mut model = NaiveBufferModel::from_tokens(initial);
        let mut buf = Buffer::from_text(BufferId(1), &model.text());
        assert_matches_model(&buf, &model);

        for op in &ops {
            apply_op(&mut buf, &mut model, op);
            assert_matches_model(&buf, &model);
        }
    }

    #[test]
    fn prop_full_undo_redo_round_trip(
        initial in arb_tokens(0, 20),
        ops in prop::collection::vec(
            prop_oneof![
                3 => (any::<usize>(), arb_tokens(1, 6))
                    .prop_map(|(pos_seed, text)| BufferOp::Insert { pos_seed, text }),
                2 => (any::<usize>(), any::<usize>())
                    .prop_map(|(a_seed, b_seed)| BufferOp::Delete { a_seed, b_seed }),
                2 => (any::<usize>(), any::<usize>(), arb_tokens(0, 5))
                    .prop_map(|(a_seed, b_seed, text)| BufferOp::Replace { a_seed, b_seed, text }),
            ],
            1..=25,
        ),
    ) {
        let mut model = NaiveBufferModel::from_tokens(initial);
        let mut buf = Buffer::from_text(BufferId(1), &model.text());

        let mut snapshots = vec![model.text()];
        for op in &ops {
            let before_dirty = model.current_node;
            apply_op(&mut buf, &mut model, op);
            if model.current_node != before_dirty {
                snapshots.push(model.text());
            }
        }

        // Undo all the way back to root.
        for expected in snapshots.iter().rev().skip(1) {
            let expected_cursor = model.undo();
            let actual_cursor = buf.undo();
            assert_eq!(actual_cursor, expected_cursor);
            assert_eq!(buf.text(), *expected);
        }
        assert!(!buf.can_undo());
        assert!(!buf.is_dirty());
        assert_eq!(buf.undo(), None);

        // Redo all the way forward to the final snapshot.
        for expected in snapshots.iter().skip(1) {
            let expected_cursor = model.redo();
            let actual_cursor = buf.redo();
            assert_eq!(actual_cursor, expected_cursor);
            assert_eq!(buf.text(), *expected);
        }
        assert!(!buf.can_redo());
        assert_eq!(buf.redo(), None);
        assert_matches_model(&buf, &model);
    }

    #[test]
    fn prop_pos_byte_and_char_round_trip_unicode(initial in arb_tokens(1, 40)) {
        let model = NaiveBufferModel::from_tokens(initial);
        let buf = Buffer::from_text(BufferId(1), &model.text());

        for line in 0..model.len_lines() {
            let grapheme_len = model.line_grapheme_len(line);
            for col in 0..=grapheme_len {
                let pos = Position::new(line, col);
                let byte_idx = model.pos_to_byte(pos);
                let char_idx = model.pos_to_char(pos);

                assert_eq!(buf.pos_to_byte(pos), byte_idx);
                assert_eq!(buf.byte_to_pos(byte_idx), pos);
                assert_eq!(buf.pos_to_char(pos), char_idx);
                assert_eq!(buf.char_to_pos(char_idx), pos);

                // Every byte strictly inside a multi-byte grapheme maps back to that grapheme.
                if col < grapheme_len {
                    let next_byte = model.pos_to_byte(Position::new(line, col + 1));
                    for interior in byte_idx..next_byte {
                        assert_eq!(buf.byte_to_pos(interior), pos);
                    }
                }
            }
        }
    }

    #[test]
    fn prop_overlapping_multi_edit_rejected_atomically(
        initial in arb_tokens(6, 20),
        a_seed in any::<usize>(),
        b_seed in any::<usize>(),
    ) {
        let model = NaiveBufferModel::from_tokens(initial);
        let mut buf = Buffer::from_text(BufferId(1), &model.text());
        let len = model.tokens.len();

        // Construct two strictly overlapping ranges [s1, e1) and [s2, e2) with s1 < s2 < e1 <= e2.
        let s1 = a_seed % (len - 3);
        let s2 = s1 + 1;
        let e1 = s2 + 1 + (b_seed % (len - s2 - 1));
        let e2 = (e1 + 1).min(len);

        let r1 = Range::new(model.token_idx_to_pos(s1), model.token_idx_to_pos(e1));
        let r2 = Range::new(model.token_idx_to_pos(s2), model.token_idx_to_pos(e2));

        let before_text = buf.text();
        let before_version = buf.version();
        let before_dirty = buf.is_dirty();

        let tx = Transaction::new(
            vec![Edit::replace(r1, "X"), Edit::replace(r2, "Y")],
            Position::zero(),
            Position::zero(),
        );
        let result = buf.apply(tx);
        assert_eq!(result, Err(CoreError::OverlappingEdits));
        assert_eq!(buf.text(), before_text);
        assert_eq!(buf.version(), before_version);
        assert_eq!(buf.is_dirty(), before_dirty);
    }
}
