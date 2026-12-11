//! Phase 0 smoke test confirming all shared contract types compile headlessly without `egui`.

use vimrs::config::{Color, Config, Theme};
use vimrs::core::{BufferId, Cursor, Edit, LineEnding, Position, Range, TextEncoding, Transaction};
use vimrs::ex::{ExCommand, LineRange, OptionToggle, SearchDirection, SetOption, SubstituteFlags};
use vimrs::modal::{
    Action, CursorShape, KeyCode, KeyEvent, KeyModifiers, Mode, Motion, Operator, Register,
    TextObject, TextObjectScope, VisualKind,
};
use vimrs::syntax::{HighlightGroup, LanguageId, Span};
use vimrs::window::{SplitDirection, SplitLayout, Window, WindowId};

#[test]
fn phase0_contracts_link_and_zero_egui_dependency() {
    let pos = Position::new(1, 2);
    let range = Range::new(Position::zero(), pos).normalized();
    assert!(!range.is_empty());
    assert!(range.contains(Position::zero()));

    let tx = Transaction::single(
        Edit::insert(Position::zero(), "hello"),
        Position::zero(),
        Position::new(0, 5),
    );
    assert!(!tx.is_empty());

    assert_eq!(Mode::Normal.cursor_shape(), CursorShape::Block);
    assert_eq!(Mode::Insert.cursor_shape(), CursorShape::Bar);
    assert_eq!(Mode::Replace.cursor_shape(), CursorShape::Underline);
    assert_eq!(
        Mode::Visual(VisualKind::Line).cursor_shape(),
        CursorShape::Block
    );

    let key = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE);
    assert_eq!(key, KeyEvent::char('d'));

    let _action = Action::Move {
        motion: Motion::WordForward,
        count: 1,
    };
    let _op = Operator::Delete;
    let _obj = (TextObjectScope::Inner, TextObject::Word);
    let _reg = Register::SystemClipboard;

    let _cmd = ExCommand::Substitute {
        range: LineRange::All,
        pattern: String::from("a"),
        replacement: String::from("b"),
        flags: SubstituteFlags {
            global: true,
            case_insensitive: false,
        },
    };
    let _opt = SetOption::Number(OptionToggle::Enable);
    let _dir = SearchDirection::Forward;

    let _span = Span::new(range, HighlightGroup::Keyword);
    assert_eq!(LanguageId::from_extension("rs"), LanguageId::Rust);

    let cfg = Config::default();
    assert_eq!(cfg.theme, Theme::classic_dark());
    assert_eq!(Color::rgb(0x1D, 0x20, 0x21).to_hex(), "#1D2021");

    let win = Window::new(WindowId(1), BufferId(1));
    assert_eq!(win.cursor, Cursor::at(0, 0));
    let layout = SplitLayout::new(WindowId(1));
    assert!(matches!(SplitDirection::Vertical, SplitDirection::Vertical));
    let _ = (layout.root(), LineEnding::Lf, TextEncoding::Utf8);
}
