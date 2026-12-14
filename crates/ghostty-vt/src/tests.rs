use super::parser::CONTINUATION_MAX_BYTES;
use super::*;

fn vt(cols: u16, rows: u16, sb: usize, input: &[u8]) -> Terminal {
    let mut t = Terminal::new(cols, rows, sb);
    t.write(input);
    t
}

fn ask(t: &mut Terminal, q: &[u8]) -> String {
    t.write(q);
    String::from_utf8_lossy(&t.take_responses()).into_owned()
}

#[test]
fn continuation_display_subscription_and_query_contracts() {
    for prefix in [
        b"\x1b_Gm=1;AAAA".as_slice(),
        b"\x1b]2;title",
        b"\x1bP+q544",
        b"\x1b[31",
        b"\xf0\x9f",
    ] {
        assert_eq!(vt(80, 24, 1 << 20, prefix).continuation().unwrap(), prefix);
    }
    let mut screen = vt(80, 24, 1 << 20, b"\x1b_Gm=1;");
    screen.write(&vec![b'A'; CONTINUATION_MAX_BYTES]);
    assert!(screen.continuation().is_none());
    assert_eq!(screen.write_until_ground(b"AAAA"), None);
    assert_eq!(
        screen.write_until_ground(b"AA\x1b\\\x1b_Gm=1;BBBB"),
        Some(4)
    );
    assert_eq!(screen.continuation(), Some(Vec::new()));

    let mut t = vt(80, 24, 0, b"\x1b[?2031h");
    t.take_responses();
    t.set_display(
        Some([1, 2, 3]),
        Some([255; 3]),
        Some([4, 5, 6]),
        Some((9, 18)),
    );
    assert_eq!(t.take_responses(), b"\x1b[?997;2n", "dark to light");
    t.set_display(None, Some([0; 3]), None, None);
    assert_eq!(t.take_responses(), b"\x1b[?997;1n", "light to dark");
    t.set_display(Some([7, 8, 9]), None, None, None);
    assert_eq!(t.take_responses(), b"\x1b[?997;1n", "foreground changed");
    t.set_display(None, None, Some([10, 11, 12]), None);
    assert_eq!(t.take_responses(), b"\x1b[?997;1n", "cursor changed");
    t.set_display(
        Some([7, 8, 9]),
        Some([0; 3]),
        Some([10, 11, 12]),
        Some((10, 20)),
    );
    t.set_display(None, None, None, None);
    assert!(
        t.take_responses().is_empty(),
        "repeated colors and cell size are silent"
    );
    t.write(b"\x1b]10;?\x07\x1b]11;?\x07\x1b]12;?\x07\x1b[?996n\x1b[16t");
    assert_eq!(
        t.take_responses(),
        b"\x1b]10;rgb:0707/0808/0909\x07\x1b]11;rgb:0000/0000/0000\x07\x1b]12;rgb:0a0a/0b0b/0c0c\x07\x1b[?997;1n\x1b[6;20;10t"
    );

    let mut unsub = Terminal::new(80, 24, 0);
    unsub.set_display(None, Some([255; 3]), None, None);
    assert!(unsub.take_responses().is_empty());
    unsub.write(b"\x1b[?2031h\x1b[?2031l");
    unsub.take_responses();
    unsub.set_display(None, Some([0; 3]), None, None);
    assert!(
        unsub.take_responses().is_empty(),
        "disabled subscription stays silent"
    );

    let mut q = Terminal::new(80, 24, 1 << 20);
    q.set_xtversion("WezTerm 20240203");
    q.set_display(
        Some([1, 2, 3]),
        Some([0xff, 0xff, 0xff]),
        None,
        Some((9, 18)),
    );
    for (query, expected) in [
        (b"\x1b[c".as_slice(), "\x1b[?62;22c"),
        (b"\x1b[>c", "\x1b[>1;10;0c"),
        (b"\x1b[3;5H\x1b[6n", "\x1b[3;5R"),
        (b"\x1b[?996n", "\x1b[?997;2n"),
        (b"\x1b[16t", "\x1b[6;18;9t"),
        (b"\x1b[18t", "\x1b[8;24;80t"),
        (b"\x1b[?2004$p", "\x1b[?2004;2$y"),
        (b"\x1b[?u", "\x1b[?0u"),
    ] {
        assert_eq!(ask(&mut q, query), expected);
    }
    assert!(ask(&mut q, b"\x1b[>q").contains("WezTerm 20240203"));
    assert!(ask(&mut q, b"\x1b]11;?\x07").contains("rgb:ffff/ffff/ffff"));
    assert!(ask(&mut q, b"\x1b]10;?\x07").contains("rgb:0101/0202/0303"));
}

#[test]
fn snapshot_paint_modes_and_resize_contracts() {
    let mut viewer = vt(40, 10, 0, b"\x1b[?1000h\x1b[?1006h\x1b[?2004h\x1b[?1004h");
    viewer.write(&Terminal::new(40, 10, 0).paint(0));
    for mode in [1000, 1006, 2004, 1004] {
        assert!(!viewer.dec_mode(mode), "mode {mode} left on");
    }
    viewer.write(&vt(40, 10, 0, b"\x1b[?1000h").paint(0));
    assert!(
        viewer.dec_mode(1000),
        "and the screen's own modes come back"
    );

    let mut snap_t = Terminal::new(20, 3, 1 << 20);
    for i in 0..10 {
        snap_t.write(format!("line {i}\r\n").as_bytes());
    }
    let text = snap_t.plain_text();
    assert!(
        text.contains("line 0") && text.contains("line 9"),
        "{text:?}"
    );
    snap_t.write(b"\x1b[3");
    let mut back = Terminal::restore(&snap_t.snapshot().unwrap(), 1 << 20).unwrap();
    back.write(b"1mred\x1b[0m");
    assert_eq!(back.size(), (20, 3));
    let text = back.plain_text();
    assert!(
        text.contains("line 0") && text.contains("red") && !text.contains("1mred"),
        "{text:?}"
    );
    snap_t.write(b"m\x1b[?1049h");
    assert!(snap_t.alt_screen());
    assert!(Terminal::restore(b"garbage", 1 << 20).is_none());

    let mut painted = Terminal::new(30, 4, 1 << 20);
    for i in 0..8 {
        painted.write(format!("\x1b[31mline {i}\x1b[0m\r\n").as_bytes());
    }
    painted.write(b"\x1b]2;my title\x07\x1b[?2026h\x1b[?1004hprompt> ");
    let fresh = vt(30, 4, 1 << 20, &painted.paint(3));
    let tail4 = |x: &Terminal| {
        x.plain_text()
            .lines()
            .rev()
            .take(4)
            .map(String::from)
            .collect::<Vec<_>>()
    };
    assert_eq!(tail4(&fresh), tail4(&painted));
    assert!(fresh.plain_text().contains("line 2") && !fresh.plain_text().contains("line 1\n"));
    assert_eq!(fresh.title(), "my title");
    assert!(fresh.dec_mode(1004) && !fresh.dec_mode(2026));
    let alt = vt(30, 4, 1 << 20, b"main\r\n\x1b[?1049h\x1b[2;3Hfull screen");
    let fresh_alt = vt(30, 4, 1 << 20, &alt.paint(10));
    assert!(fresh_alt.alt_screen() && fresh_alt.plain_text().contains("full screen"));

    let paint0 = |s: &Terminal| vt(80, 24, 0, &s.paint(0)).plain_text();
    let mut rs = vt(80, 24, 1 << 20, b"alpha\r\nbeta\r\n> ");
    rs.resize(159, 42);
    rs.resize(80, 24);
    let t1 = paint0(&rs);
    assert!(t1.contains("alpha") && t1.contains('>'), "{t1:?}");
    for i in 0..30 {
        rs.write(format!("row-{i}\r\n").as_bytes());
    }
    rs.resize(159, 42);
    rs.resize(80, 24);
    let t2 = paint0(&rs);
    assert!(t2.contains("row-29") && !t2.contains("row-0\n"), "{t2:?}");
}

#[test]
fn alternate_screen_attach_isolation_and_repaint_contracts() {
    for mode in [47, 1047, 1049] {
        for history in [0, 3] {
            let mut source = Terminal::new(30, 4, 1 << 20);
            for i in 0..8 {
                source.write(format!("line {i}\r\n").as_bytes());
            }
            source.write(format!("\x1b[31mprompt> \x1b[?{mode}h\x1b[2;3HALT\x1b[").as_bytes());
            let before = source.snapshot().unwrap();
            let mut viewer = vt(30, 4, 1 << 20, b"stale primary\x1b[?1049hSTALE ALT");
            viewer.write(&source.paint(history));
            assert_eq!(
                source.snapshot().unwrap(),
                before,
                "painting must not change live terminal"
            );
            assert_eq!(viewer.screen_rows(), source.screen_rows());
            viewer.write(&source.continuation().unwrap());
            for t in [&mut source, &mut viewer] {
                t.write(format!("0m\x1b[?{mode}lafter\r\n").as_bytes());
            }
            assert_eq!(
                viewer.screen_rows(),
                source.screen_rows(),
                "mode {mode}, history {history}"
            );
            assert_eq!(viewer.plain_text().contains("line 3"), history > 0);
        }
    }

    let mut iso = vt(
        30,
        6,
        1 << 20,
        b"one\r\ntwo\r\n\x1b[31m\x1b[2;4r\x1b(0\x1b[?1049h\x1b[0m\x1b(B\x1b[r\x1b[Hqwerty\r\na\r\nb\r\nc\r\nd\r\ne\r\nf\r\ng",
    );
    let mut iso_v = vt(30, 6, 1 << 20, &iso.paint(0));
    assert_eq!(
        (iso_v.screen_rows(), iso_v.replay()),
        (iso.screen_rows(), iso.replay())
    );
    for t in [&mut iso, &mut iso_v] {
        t.write(b"\x1b[?1049lx\r\ny\r\nz");
    }
    assert_eq!(
        (iso_v.screen_rows(), iso_v.replay()),
        (iso.screen_rows(), iso.replay())
    );

    let active = vt(
        30,
        4,
        1 << 20,
        b"main\r\n\x1b[?47h\x1b[?1049hALT\x1b[?1049lDONE",
    );
    assert!(!active.alt_screen());
    let fresh = vt(30, 4, 1 << 20, &active.paint(10));
    assert!(!fresh.alt_screen() && fresh.screen_rows() == active.screen_rows());
    for enter in [47, 1047, 1049] {
        for exit in [None, Some(47), Some(1047), Some(1049)] {
            let mut t = vt(
                30,
                4,
                1 << 20,
                format!("main\r\n\x1b[?{enter}h\x1b[2;3HALT").as_bytes(),
            );
            if let Some(exit) = exit {
                t.write(format!("\x1b[?{exit}lDONE").as_bytes());
            }
            let paint = t.paint(10);
            for viewer_mode in [None, Some(47), Some(1047), Some(1049)] {
                let mut viewer = Terminal::new(30, 4, 1 << 20);
                if let Some(mode) = viewer_mode {
                    viewer.write(format!("old main\x1b[?{mode}hOLD ALT").as_bytes());
                }
                viewer.write(&paint);
                let case = (enter, exit, viewer_mode);
                assert_eq!(viewer.alt_screen(), t.alt_screen(), "{case:?}");
                assert_eq!(viewer.screen_rows(), t.screen_rows(), "{case:?}");
                assert!(!viewer.dec_mode(47) && !viewer.dec_mode(1047), "{case:?}");
                assert_eq!(viewer.dec_mode(1049), t.alt_screen(), "{case:?}");
            }
        }
    }
}

#[test]
fn osc_status_and_title_contracts() {
    let mut t = vt(
        80,
        24,
        1 << 20,
        b"\x1b]7501;state=working:app=claude-code:progress=40\x1b\\\
\x1b]7501;state=blocked:kind=permission:id=a/b:msg=QXBwbHk/\x07\
\x1b]7501;state=clear\x1b\\\x1b]7501;state=bogus\x1b\\",
    );
    let reports = t.take_status_reports();
    assert_eq!(reports.len(), 3, "{reports:?}");
    assert_eq!(
        (
            reports[0].state,
            reports[0].progress,
            reports[0].app.as_str()
        ),
        ("working", Some(40), "claude-code")
    );
    assert_eq!(
        (
            reports[1].kind,
            reports[1].id.as_str(),
            reports[1].message.as_str()
        ),
        (Some("permission"), "a/b", "Apply?")
    );
    assert_eq!(reports[2].state, "clear");
    assert!(ask(&mut t, b"\x1b]7501;?\x1b\\").starts_with("\x1b]7501;?"));
    assert!(!t.take_title_changed());
    t.write(b"\x1b]2;hi\x07");
    assert!(t.take_title_changed());

    let mut b64 = vt(
        80,
        24,
        1 << 20,
        b"\x1b]7501;state=working:title=SGVsbG8=:msg=5Lit5paH\x07\x1b]7501;state=done:title=YQ==:msg=not!b64\x07",
    );
    let b64_reports = b64.take_status_reports();
    assert_eq!(b64_reports.len(), 2, "{b64_reports:?}");
    assert_eq!(
        (
            b64_reports[0].title.as_str(),
            b64_reports[0].message.as_str()
        ),
        ("Hello", "中文")
    );
    assert_eq!(
        (
            b64_reports[1].title.as_str(),
            b64_reports[1].message.as_str()
        ),
        ("a", "not!b64")
    );
}

#[test]
fn wheel_grapheme_and_replay_contracts() {
    let mut wheel = Terminal::new(20, 4, 1 << 20);
    assert!(wheel.wheel(true).is_empty(), "no mouse reports asked for");
    wheel.write(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h");
    assert_eq!(
        String::from_utf8_lossy(&wheel.wheel(true)),
        "\x1b[<64;11;3M"
    );
    assert_eq!(
        String::from_utf8_lossy(&wheel.wheel(false)),
        "\x1b[<65;11;3M"
    );
    wheel.write(b"hello\r\nworld  \x1b[2;19H\xe2\x94\x82");
    let rows = wheel.screen_rows();
    assert_eq!(
        (rows.len(), rows[0].as_str()),
        (4, format!("{:<20}", "hello").as_str())
    );
    assert!(
        rows[1].starts_with("world") && rows[1].chars().nth(18) == Some('│'),
        "{:?}",
        rows[1]
    );
    assert!(rows.iter().all(|r| r.chars().count() == 20));

    let mut graph = Terminal::new(10, 2, 0);
    assert_eq!(ask(&mut graph, b"\x1b[?2027$p"), "\x1b[?2027;1$y");
    graph.write("\u{270d}\u{fe0f}!".as_bytes());
    assert_eq!(graph.plain_text().trim_end(), "\u{270d}\u{fe0f}!");
    graph.write(b"\x1bc");
    assert!(graph.dec_mode(2027), "a reset keeps it on");

    let mut old = vt(
        80,
        24,
        1 << 20,
        b"\x1b[?1000h\x1b[?2004h\x1b]2;old title\x1b\\",
    );
    for i in 0..30 {
        old.write(format!("line-{i}\r\n").as_bytes());
    }
    old.write(b"\x1b[38;2;255;0;0mred\x1b[0m\r\n\r\n");
    let replay = old.replay();
    assert!(String::from_utf8_lossy(&replay).contains("255;0;0"));
    let new = vt(80, 24, 1 << 20, &replay);
    let text = new.plain_text();
    assert!(
        text.contains("line-0") && text.contains("line-29") && text.trim_end().ends_with("red"),
        "{text:?}"
    );
    assert!(!new.dec_mode(1000) && !new.dec_mode(2004) && new.title().is_empty());

    let fs_old = vt(80, 24, 1 << 20, b"$ agent\r\n\x1b[?1049h\x1b[Hlast-frame");
    let fs_new = vt(80, 24, 1 << 20, &fs_old.replay());
    let fs_text = fs_new.plain_text();
    assert!(
        !fs_new.alt_screen()
            && fs_text.find("$ agent") < fs_text.find("last-frame")
            && fs_text.contains("$ agent")
    );
}
