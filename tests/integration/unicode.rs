//! Unicode Thai combining vowels/tone marks and multi-codepoint emoji
//! grapheme-cluster navigation, editing, deletion, search/substitute, undo/redo, and file I/O.

use tempfile::TempDir;
use vimrs::core::Position;

use super::helpers::{cursor, editor_with, keys, text};

const THAI_SAMPLE: &str = "สวัสดีครับ ผู้หญิง น้ำแข็ง ก้";
const EMOJI_SAMPLE: &str = "👨‍👩‍👧‍👦 🇹🇭 👍🏽";

#[test]
fn thai_combining_vowels_and_tone_marks_navigate_and_delete_atomically() {
    let mut ed = editor_with(THAI_SAMPLE);

    // "สวัสดีครับ" has 7 grapheme clusters: ส(0), วั(1), ส(2), ดี(3), ค(4), รั(5), บ(6).
    assert_eq!(cursor(&ed), Position::new(0, 0));
    keys(&mut ed, "l");
    assert_eq!(cursor(&ed), Position::new(0, 1));
    assert_eq!(
        ed.active_buffer().grapheme_at(Position::new(0, 1)),
        Some(String::from("วั"))
    );

    // Deleting 'วั' with a single `x` removes both base consonant and combining vowel together.
    keys(&mut ed, "x");
    assert_eq!(text(&ed), "สสดีครับ ผู้หญิง น้ำแข็ง ก้");

    // Undo restores the exact combining cluster.
    keys(&mut ed, "u");
    assert_eq!(text(&ed), THAI_SAMPLE);

    // Jump to end of line (`$`) lands on the final grapheme 'ก้' (base + mai tho).
    keys(&mut ed, "$");
    let last_col = cursor(&ed).col_grapheme;
    assert_eq!(
        ed.active_buffer().grapheme_at(Position::new(0, last_col)),
        Some(String::from("ก้"))
    );

    // Single `x` deletes the entire 'ก้' grapheme atomically.
    keys(&mut ed, "x");
    assert_eq!(text(&ed), "สวัสดีครับ ผู้หญิง น้ำแข็ง ");

    // Undo and redo round-trip cleanly.
    keys(&mut ed, "u");
    assert_eq!(text(&ed), THAI_SAMPLE);
    keys(&mut ed, "<C-r>");
    assert_eq!(text(&ed), "สวัสดีครับ ผู้หญิง น้ำแข็ง ");
}

#[test]
fn thai_insert_backspace_ciw_search_and_substitute() {
    let mut ed = editor_with(THAI_SAMPLE);

    // Jump to "ผู้หญิง" via `w` and delete the whole 'ผู้' cluster (ผ + ู + ้) with one `x`.
    keys(&mut ed, "w");
    assert_eq!(
        ed.active_buffer().grapheme_at(cursor(&ed)),
        Some(String::from("ผู้"))
    );
    keys(&mut ed, "x");
    assert_eq!(text(&ed), "สวัสดีครับ หญิง น้ำแข็ง ก้");
    keys(&mut ed, "u");
    assert_eq!(text(&ed), THAI_SAMPLE);

    // Move to "น้ำแข็ง", verify first grapheme is "น้ำ" (น + ้ + ำ), and replace word with ciw.
    keys(&mut ed, "w");
    assert_eq!(
        ed.active_buffer().grapheme_at(cursor(&ed)),
        Some(String::from("น้ำ"))
    );
    keys(&mut ed, "ciwกาแฟ<Esc>");
    assert_eq!(text(&ed), "สวัสดีครับ ผู้หญิง กาแฟ ก้");

    // Insert Thai combining cluster and delete it cleanly with a single <BS>.
    keys(&mut ed, "A ที่<BS><Esc>");
    assert_eq!(text(&ed), "สวัสดีครับ ผู้หญิง กาแฟ ก้ ");

    // Search and substitute on Thai text.
    keys(&mut ed, ":%s/กาแฟ/น้ำแข็ง/g<CR>");
    assert_eq!(text(&ed), "สวัสดีครับ ผู้หญิง น้ำแข็ง ก้ ");
    keys(&mut ed, "0/ผู้หญิง<CR>");
    assert_eq!(
        ed.active_buffer().grapheme_at(cursor(&ed)),
        Some(String::from("ผู้"))
    );
}

#[test]
fn multi_codepoint_emoji_zwj_flag_and_skin_tone_editing() {
    let mut ed = editor_with(EMOJI_SAMPLE);

    // 5 grapheme clusters: 👨‍👩‍👧‍👦 (0), ' ' (1), 🇹🇭 (2), ' ' (3), 👍🏽 (4).
    assert_eq!(ed.active_buffer().line_grapheme_len(0), 5);
    assert_eq!(
        ed.active_buffer().grapheme_at(Position::new(0, 0)),
        Some(String::from("👨‍👩‍👧‍👦"))
    );
    assert_eq!(
        ed.active_buffer().grapheme_at(Position::new(0, 2)),
        Some(String::from("🇹🇭"))
    );
    assert_eq!(
        ed.active_buffer().grapheme_at(Position::new(0, 4)),
        Some(String::from("👍🏽"))
    );

    // Single `x` deletes the entire 7-codepoint ZWJ family emoji atomically.
    keys(&mut ed, "x");
    assert_eq!(text(&ed), " 🇹🇭 👍🏽");

    // Move right onto 🇹🇭 and delete the entire 2-codepoint flag atomically.
    keys(&mut ed, "lx");
    assert_eq!(text(&ed), "  👍🏽");

    // Move right onto 👍🏽 and delete the skin-tone emoji atomically.
    keys(&mut ed, "lx");
    assert_eq!(text(&ed), "  ");

    // Three undos restore all three multi-codepoint emoji cleanly.
    keys(&mut ed, "3u");
    assert_eq!(text(&ed), EMOJI_SAMPLE);

    // Three redos replay the deletions; undo back again.
    keys(&mut ed, "3<C-r>");
    assert_eq!(text(&ed), "  ");
    keys(&mut ed, "3u");
    assert_eq!(text(&ed), EMOJI_SAMPLE);

    // Insert mode <BS> deletes a full multi-codepoint emoji cluster in one keypress.
    keys(&mut ed, "A<BS><Esc>");
    assert_eq!(text(&ed), "👨‍👩‍👧‍👦 🇹🇭 ");
    keys(&mut ed, "u");
    assert_eq!(text(&ed), EMOJI_SAMPLE);
}

#[test]
fn mixed_thai_and_emoji_visual_yank_paste_and_disk_round_trip() {
    let dir = TempDir::new().expect("create tempdir");
    let path = dir.path().join("unicode_roundtrip.txt");

    let initial = format!("{THAI_SAMPLE}\n{EMOJI_SAMPLE}\n");
    std::fs::write(&path, &initial).expect("write unicode file");

    let mut ed = editor_with("");
    ed.open_file(&path).expect("open unicode file");
    assert_eq!(text(&ed), format!("{THAI_SAMPLE}\n{EMOJI_SAMPLE}"));

    // Visual-char select "สวัสดี" (4 graphemes: 0:ส, 1:วั, 2:ส, 3:ดี), yank, and append to line 2.
    keys(&mut ed, "vlllyj$p");
    assert_eq!(text(&ed), format!("{THAI_SAMPLE}\n{EMOJI_SAMPLE}สวัสดี"));

    // Save atomically and verify exact UTF-8 bytes on disk.
    keys(&mut ed, ":w<CR>");
    let saved = std::fs::read_to_string(&path).expect("read saved unicode file");
    assert_eq!(saved, format!("{THAI_SAMPLE}\n{EMOJI_SAMPLE}สวัสดี\n"));
}
