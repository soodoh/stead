//! Seam 3 of quick select: screen lines and keys in; the matches, their labels and what is copied
//! or pasted out.

use std::borrow::Cow;

use ratatui::buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Size;
use stead_cli::copy_mode::{Cell, Line, LineSource, Outcome, Position, Start, Wrap};
use stead_cli::quick_select::QuickSelect;

#[derive(Debug)]
struct Lines(Vec<Line>);

impl LineSource for Lines {
    fn line_count(&self) -> usize {
        self.0.len()
    }

    fn line(&self, index: usize) -> Cow<'_, Line> {
        Cow::Borrowed(&self.0[index])
    }
}

/// One line for each line of `text`. One that ends in `↩` wraps right there.
fn lines(text: &str) -> Lines {
    let lines = text.lines().map(|text| {
        let shown = text.trim_end_matches('↩');
        let cells = shown.chars().map(|character| {
            let mut drawn = buffer::Cell::default();
            drawn.set_char(character);
            Cell::new(drawn)
        });
        Line {
            cells: cells.collect(),
            wraps: (shown != text).then_some(Wrap::Direct),
            ..Line::default()
        }
    });
    Lines(lines.collect())
}

/// Quick select over all of `source`, with the cursor here.
fn over(source: &Lines, line: usize, column: usize) -> QuickSelect {
    let size = Size::new(200, source.0.len().try_into().unwrap());
    let cursor = Position { line, column };
    QuickSelect::new(source, size, Start { top: 0, cursor })
}

/// What is picked out of `text`, in the order it is in.
#[track_caller]
fn found(text: &str) -> Vec<String> {
    let quick = over(&lines(text), 0, 0);
    let mut matches: Vec<_> = quick.matches().iter().collect();
    matches.sort_by_key(|it| it.at());
    matches.iter().map(|it| it.text().to_owned()).collect()
}

/// What each label stands for, from the one nearest the cursor.
fn labelled(quick: &QuickSelect) -> Vec<(&str, &str)> {
    let matches = quick.matches().iter();
    matches.map(|it| (it.label(), it.text())).collect()
}

#[track_caller]
fn assert_found(cases: &[(&str, &[&str])]) {
    for (text, expected) in cases {
        assert_eq!(found(text), *expected, "in {text:?}");
    }
}

#[test]
fn it_finds_web_addresses_without_the_sentence_around_them() {
    assert_found(&[
        (
            "See https://a.dev/x?y=1#z, or (http://b.dev/c_(d)).",
            &["https://a.dev/x?y=1#z", "http://b.dev/c_(d)"],
        ),
        (
            "git clone ssh://git@host.dev:22/a.git file:///tmp/a.log",
            &["ssh://git@host.dev:22/a.git", "file:///tmp/a.log"],
        ),
        ("--registry=https://r.dev/npm/", &["https://r.dev/npm/"]),
        ("│https://a.dev/in/a/box│", &["https://a.dev/in/a/box"]),
        ("Not http, https:// or ssh://.", &[]),
    ]);
}

#[test]
fn it_finds_absolute_and_relative_paths() {
    assert_found(&[
        (
            "cat /etc/hosts ~/.zshrc ./run.sh ../up/one",
            &["/etc/hosts", "~/.zshrc", "./run.sh", "../up/one"],
        ),
        (
            "Edit crates/stead-cli/src/lib.rs, then .github/workflows/ci.yml.",
            &["crates/stead-cli/src/lib.rs", ".github/workflows/ci.yml"],
        ),
        (
            "'$HOME/bin' (src/) node_modules/@types/node",
            &["$HOME/bin", "src/", "node_modules/@types/node"],
        ),
        ("cd /tmp/a/.. now", &["/tmp/a/.."]),
        // Neither a number nor a slash on its own is a path.
        ("open 24/7 since 12/27/2026, a / b // c ./ /32", &[]),
    ]);
}

#[test]
fn a_path_keeps_its_route_folders_and_escapes_but_not_a_prompts_sign() {
    assert_found(&[
        ("dev@box:~/Projects/stead$ ls", &["~/Projects/stead"]),
        (
            "app/(auth)/login.tsx:3 src/app/[id]/page.tsx pages/posts/[...slug].tsx",
            &[
                "app/(auth)/login.tsx:3",
                "src/app/[id]/page.tsx",
                "pages/posts/[...slug].tsx",
            ],
        ),
        ("/tmp/a%20b/c", &["/tmp/a%20b/c"]),
        // Brackets and parentheses around a path, or a call after it, aren't part of it.
        (
            "[src/a.rs] (see ./b) x/y/(z) w/[0]",
            &["src/a.rs", "./b", "x/y/", "w/"],
        ),
        // Nor is an assignment before it.
        ("PATH=/usr/bin", &["/usr/bin"]),
    ]);
}

#[test]
fn it_finds_references_to_a_line_of_a_file() {
    assert_found(&[
        ("  --> src/main.rs:12:5", &["src/main.rs:12:5"]),
        (
            "lib.rs:7: unused, see ./a/b:3 and Makefile:40: all",
            &["lib.rs:7", "./a/b:3", "Makefile:40"],
        ),
        ("at /srv/app/index.js:10:2)", &["/srv/app/index.js:10:2"]),
        // A word or a time before a colon is no file.
        ("error:5 at 12:30:45, step 2: done", &[]),
        ("lib.rs:abc", &[]),
    ]);
}

#[test]
fn what_a_matched_line_says_is_not_taken_for_its_number() {
    // As `grep -r`, `grep -rn` and `grep --column` print the lines they matched.
    assert_found(&[
        (
            "/etc/hosts:127.0.0.1 localhost",
            &["/etc/hosts", "127.0.0.1"],
        ),
        ("hosts.txt:127.0.0.1 localhost", &["127.0.0.1"]),
        (
            "/etc/hosts:1:127.0.0.1 localhost",
            &["/etc/hosts:1", "127.0.0.1"],
        ),
        ("app.log:2026-12-27 10:00:00 error", &[]),
        ("logs/app.log:2026/12/27 10:00:00 error", &["logs/app.log"]),
        ("logs/app.log:12/27/2026 error", &["logs/app.log"]),
        ("app.log:12:2026-12-27 10:00", &["app.log:12"]),
        ("a/b.md:1/2 cup", &["a/b.md"]),
        ("a/b.md:12:1/2 cup", &["a/b.md:12"]),
        ("logs/app.log:12:30:45 error", &["logs/app.log"]),
        ("logs/app.log:12:30:45.123 error", &["logs/app.log"]),
        ("logs/app.log:7:12:30:45 error", &["logs/app.log:7"]),
        ("logs/app.log:12:12:30:45 error", &["logs/app.log:12"]),
        ("logs/app.log:7:3:12:30:45 error", &["logs/app.log:7:3"]),
        ("logs/app.log:7:12:30 error", &["logs/app.log:7"]),
        ("3:fe80::1 box", &["fe80::1"]),
        ("  3:::1 localhost", &["::1"]),
        ("/etc/hosts:3:fe80::1 box", &["/etc/hosts:3", "fe80::1"]),
        (
            "/etc/hosts:3:2001:db8::1 box",
            &["/etc/hosts:3", "2001:db8::1"],
        ),
        ("/etc/hosts:2001:db8::1 box", &["/etc/hosts", "2001:db8::1"]),
        ("/tmp/cafe:3:fd00::5", &["/tmp/cafe:3", "fd00::5"]),
        ("hosts.txt:12:5:fe80::1", &["hosts.txt:12:5", "fe80::1"]),
    ]);
}

#[test]
fn a_line_number_stays_before_code_that_looks_like_an_address() {
    assert_found(&[
        ("src/index.css:5::root {", &["src/index.css:5"]),
        ("index.css:5::root {", &["index.css:5"]),
        ("src/index.css:5:1::root {", &["src/index.css:5:1"]),
        ("src/index.css:2400::root {", &["src/index.css:2400"]),
        ("src/a.css:5:::before", &["src/a.css:5"]),
        ("doc.adoc:3::toc:", &["doc.adoc:3"]),
        ("x.rst:12::orphan:", &["x.rst:12"]),
        ("src/lib.rs:12::foo", &["src/lib.rs:12"]),
        ("src/lib.rs:12:: foo", &["src/lib.rs:12"]),
        ("src/lib.rs:2012:: foo", &["src/lib.rs:2012"]),
        ("src/a.rs:12:::std::x", &["src/a.rs:12"]),
        ("src/de.rs:12:de::Error", &["src/de.rs:12"]),
        ("foo.cpp:12:A::A() {", &["foo.cpp:12"]),
        ("foo.cpp:2012:A::A() {", &["foo.cpp:2012"]),
        ("foo.cpp:2012:A::B b;", &["foo.cpp:2012"]),
        ("src/foo.cpp:12:Fade::Fade() {", &["src/foo.cpp:12"]),
        ("src/foo.cpp:Fade::Fade() {", &["src/foo.cpp"]),
        // Without a file, as `grep -n` prints those of only one.
        ("12:A::A() {", &[]),
        ("12:: foo", &[]),
    ]);
}

#[test]
fn an_address_is_whole_where_its_first_group_could_be_a_line() {
    assert_found(&[
        ("2400:3200::1", &["2400:3200::1"]),
        ("2400:3200::1 dns", &["2400:3200::1"]),
        ("2620:2001::5", &["2620:2001::5"]),
        ("2620:fe::fe", &["2620:fe::fe"]),
        ("64:ff9b::1", &["64:ff9b::1"]),
        ("1:2:3:4:5:6:7:8", &["1:2:3:4:5:6:7:8"]),
        ("nameserver 2400:3200::1", &["2400:3200::1"]),
        ("dns.txt:2400:3200::1", &["2400:3200::1"]),
        ("dns.txt:7:2400:3200::1", &["dns.txt:7", "2400:3200::1"]),
        ("dns.txt:7:64:ff9b::1", &["dns.txt:7", "64:ff9b::1"]),
        ("/etc/routes:2000::/3", &["/etc/routes", "2000::"]),
        ("3:2001:db8::1", &["2001:db8::1"]),
        ("12:5:2001:db8::1", &["2001:db8::1"]),
        ("a.txt:12:5:2001:db8::1", &["a.txt:12:5", "2001:db8::1"]),
        ("a.txt:12:cafe::1", &["a.txt:12", "cafe::1"]),
        ("a.txt:12:addr:fe80::1", &["a.txt:12", "fe80::1"]),
    ]);
}

#[test]
fn what_follows_a_files_name_is_found_on_its_own() {
    assert_found(&[
        ("/etc/hosts:::1 localhost", &["/etc/hosts", "::1"]),
        ("/etc/hosts:2:::1 localhost", &["/etc/hosts:2", "::1"]),
        ("hosts:::1 localhost", &["::1"]),
        ("/tmp/cafe:::1", &["/tmp/cafe", "::1"]),
        ("/tmp/my-cafe:3:fe80::1", &["/tmp/my-cafe:3", "fe80::1"]),
        ("files.txt:2024/plan.md", &["2024/plan.md"]),
        ("files.txt:2024/01/report.pdf", &["2024/01/report.pdf"]),
        ("files.txt:2024/01/02/a.log", &["2024/01/02/a.log"]),
        ("files.txt:2024-01/a.log", &["2024-01/a.log"]),
        ("files.txt:01-intro.md", &[]),
        (
            "notes.txt:12:2024/plan.md",
            &["notes.txt:12", "2024/plan.md"],
        ),
        (
            "a/b.txt:12:2024/plan.md:3",
            &["a/b.txt:12", "2024/plan.md:3"],
        ),
    ]);
}

#[test]
fn a_line_starts_inside_the_frame_around_it() {
    assert_found(&[
        ("│ -Library/x", &["Library/x"]),
        ("│ -Include/foo.h", &["Include/foo.h"]),
        ("│ -Build/x.sh │", &["Build/x.sh"]),
        (" 12 -Library/x", &["Library/x"]),
        ("│ gone │ -Library/x", &["Library/x"]),
        ("a.diff:3:-Library/x", &["a.diff:3", "Library/x"]),
        ("│ cc -Iinclude/sys", &["include/sys"]),
        ("│ 3:fe80::1 box", &["fe80::1"]),
        ("│ 2400:3200::1", &["2400:3200::1"]),
    ]);
}

#[test]
fn a_line_and_a_column_end_where_a_range_or_the_message_begins() {
    assert_found(&[
        ("src/a.rs:12:5: error", &["src/a.rs:12:5"]),
        ("see src/a.rs:12:5.", &["src/a.rs:12:5"]),
        (
            "src/a.rs:12-20 and src/a.rs:12:5-9",
            &["src/a.rs:12", "src/a.rs:12:5"],
        ),
        ("src/a.rs:12.", &["src/a.rs:12"]),
    ]);
}

#[test]
fn a_diffs_sign_and_a_compilers_flag_are_not_part_of_a_path() {
    assert_found(&[
        ("+/usr/local/bin/foo", &["/usr/local/bin/foo"]),
        ("+/target", &["/target"]),
        ("-src/old.rs", &["src/old.rs"]),
        ("  +src/new.rs:3", &["src/new.rs:3"]),
        ("++t/t0000.sh -+a/b", &["t/t0000.sh", "a/b"]),
        ("-Library/x", &["Library/x"]),
        (
            "gcc -I/usr/include -L/usr/lib -F/Library/Frameworks -isystem/opt/include",
            &[
                "/usr/include",
                "/usr/lib",
                "/Library/Frameworks",
                "/opt/include",
            ],
        ),
        (
            "cc -I./include -L../lib -I$HOME/include -Iinclude/sys -Ltarget/release",
            &[
                "./include",
                "../lib",
                "$HOME/include",
                "include/sys",
                "target/release",
            ],
        ),
        // Any other letter is a flag too where a command comes first.
        (
            "tar -C/tmp/x -C../y cc -o/tmp/out -o$OUT/a -d/",
            &["/tmp/x", "../y", "/tmp/out", "$OUT/a"],
        ),
        ("-b/c.rs", &["b/c.rs"]),
        // Inside a path they stay.
        (
            "src/app/+page.svelte stead-cli/src a/-b",
            &["src/app/+page.svelte", "stead-cli/src", "a/-b"],
        ),
        ("+page.svelte:12", &["+page.svelte:12"]),
        (
            "--- a/x +++ b/x --prefix=/usr/local",
            &["a/x", "b/x", "/usr/local"],
        ),
    ]);
}

#[test]
fn a_flag_that_comes_first_on_its_line_is_not_a_diffs_sign() {
    assert_found(&[
        (r#"    "-Iinclude/sys","#, &["include/sys"]),
        ("    '-Lbuild/lib',", &["build/lib"]),
        (r#"["-Iinclude/x"]"#, &["include/x"]),
        ("[-Iinclude/x, -Lbuild/lib]", &["include/x", "build/lib"]),
        (r#"+    "-Iinclude/sys","#, &["include/sys"]),
        (r#"-    "-Iinclude/sys","#, &["include/sys"]),
        (r#" 12     "-Iinclude/sys","#, &["include/sys"]),
        (r#"│ "-Iinclude/sys","#, &["include/sys"]),
        (r#"a.json:3:"-Iinclude/sys","#, &["a.json:3", "include/sys"]),
        (r#"    "-I/usr/include/x","#, &["/usr/include/x"]),
        // After a sign or a bullet, and blanks.
        (r"+  -Iinclude/sys \", &["include/sys"]),
        (r"- -Iinclude/sys \", &["include/sys"]),
        (r" 12 +  -Iinclude/sys \", &["include/sys"]),
        ("┃  • -Iinclude/sys", &["include/sys"]),
        // Right after a sign.
        ("+-Iinclude/sys", &["include/sys"]),
        ("+-I/usr/include/x", &["/usr/include/x"]),
        ("--I/usr/include/x", &["/usr/include/x"]),
        // On a line that goes on a command.
        (r"  -Iinclude/sys \", &["include/sys"]),
        (r"    -C/tmp/x \", &["/tmp/x"]),
        // A diff's sign can be in these places too.
        (" -Library/x", &["Library/x"]),
        ("┃  -Library/x", &["Library/x"]),
        ("--Library/x", &["Library/x"]),
        ("run --Library/x", &["Library/x"]),
        ("| -Library/x", &["Library/x"]),
    ]);
}

#[test]
fn a_port_and_a_markdown_link_are_not_taken_into_what_follows() {
    assert_found(&[
        (
            "[https://a.dev](https://a.dev)",
            &["https://a.dev", "https://a.dev"],
        ),
        ("localhost:3000/api", &[]),
        ("192.168.0.1:8080/api/x", &["192.168.0.1"]),
        ("[::1]:8080/api/x api.a.dev:3000/api", &["::1"]),
        (r#"- "3000:3000/tcp" 0.0.0.0:53->53/udp."#, &["0.0.0.0"]),
        (".env.local:2024/plan.md", &["2024/plan.md"]),
        // Digits after another word or a file are a folder.
        ("scp host:2024/logs/a.txt .", &["2024/logs/a.txt"]),
        (
            "see:1/2/a.txt error:404/not/found.html",
            &["1/2/a.txt", "404/not/found.html"],
        ),
    ]);
}

#[test]
fn it_finds_git_hashes_of_7_to_40_hex_characters() {
    let full = "357fd4d6a1b2c3d4e5f60718293a4b5c6d7e8f90";
    assert_eq!(full.len(), 40);
    assert_found(&[
        ("357fd4d feat: x (ABCDEF12)", &["357fd4d", "ABCDEF12"]),
        (&format!("commit {full}"), &[full]),
        ("9def1021..85916166", &["9def1021", "85916166"]),
        // Too short, too long, or a part of a word.
        ("357fd4 357fd4dx x357fd4d a_357fd4d", &[]),
        (&format!("{full}a"), &[]),
    ]);
}

#[test]
fn it_finds_ipv4_and_ipv6_addresses() {
    assert_found(&[
        (
            "from 192.168.0.1:8080 to 10.0.0.0/24.",
            &["192.168.0.1", "10.0.0.0"],
        ),
        (
            "[::1]:443 fe80::1%eth0 2001:db8::/32 ::ffff:10.1.2.3",
            &["::1", "fe80::1", "2001:db8::", "::ffff:10.1.2.3"],
        ),
        (
            "2001:0db8:0000:0000:0000:ff00:0042:8329: refused",
            &["2001:0db8:0000:0000:0000:ff00:0042:8329"],
        ),
        (
            "inet6 addr:fe80::2 IPv6:2001:db8::1",
            &["fe80::2", "2001:db8::1"],
        ),
        // Versions, paths of Rust items and MAC addresses aren't.
        ("v1.2.3.4 1.2.3.4.5 999.1.1.1", &[]),
        ("std::fmt de::Deserialize aa:bb:cc:dd:ee:ff ::", &[]),
    ]);
}

#[test]
fn of_matches_that_overlap_the_first_and_longest_one_stands() {
    assert_found(&[
        // The path and the hash inside an address are parts of it.
        (
            "https://a.dev/commit/357fd4d6/src/a.rs",
            &["https://a.dev/commit/357fd4d6/src/a.rs"],
        ),
        (
            "/var/log/10.0.0.1/357fd4d6.log:3",
            &["/var/log/10.0.0.1/357fd4d6.log:3"],
        ),
        // So is the IPv4 address at the end of an IPv6 one.
        ("::ffff:192.168.0.1", &["::ffff:192.168.0.1"]),
        ("deadbeef.rs:4", &["deadbeef.rs:4"]),
    ]);
}

#[test]
fn a_match_that_wraps_is_one() {
    let source = lines("see https://a.d↩\nev/some/pa↩\nth now");
    let quick = over(&source, 2, 0);
    assert_eq!(labelled(&quick), [("a", "https://a.dev/some/path")]);
}

#[test]
fn only_what_is_on_the_screen_counts() {
    let source = lines("/above\n/wraps/on↩\nto/the/screen\n/shown  /cut/off\n/below");
    let top = 2;
    let cursor = Position { line: 3, column: 0 };
    let quick = QuickSelect::new(&source, Size::new(7, 2), Start { top, cursor });
    // What is partly off the screen is still whole, and its label is where it starts to show.
    assert_eq!(
        labelled(&quick),
        [("a", "/shown"), ("s", "/wraps/onto/the/screen")]
    );
    assert_eq!(quick.matches()[1].at(), Position { line: 2, column: 0 });
}

#[test]
fn the_nearest_to_the_cursor_gets_the_first_label() {
    let source = lines("/one        /two\n\n/three\n/four  /five\n\n/six");
    let quick = over(&source, 3, 7);
    assert_eq!(
        labelled(&quick),
        [
            // On the cursor's line, then a line away, then two and three.
            ("a", "/five"),
            ("s", "/four"),
            ("d", "/three"),
            ("f", "/six"),
            // It ends nearer to the cursor than the other one starts.
            ("g", "/one"),
            ("h", "/two"),
        ]
    );
}

#[test]
fn nearness_is_to_the_closest_part_of_a_match() {
    let text = "vi /a/long/path.rs /b";
    let within = over(&lines(text), 0, 15);
    assert_eq!(labelled(&within), [("a", "/a/long/path.rs"), ("s", "/b")]);
    // On the rows of one that wraps, too.
    let source = lines("/wraps/↩\nonto/two  /c");
    let below = over(&source, 1, 2);
    assert_eq!(labelled(&below), [("a", "/wraps/onto/two"), ("s", "/c")]);
}

#[test]
fn labels_are_the_shortest_unique_home_row_sequences() {
    let paths = |count: usize| {
        let paths: Vec<_> = (0..count).map(|at| format!("/p{at}")).collect();
        let quick = over(&lines(&paths.join("\n")), 0, 0);
        let labels: Vec<_> = quick
            .matches()
            .iter()
            .map(|it| it.label().to_owned())
            .collect();
        labels
    };
    let singles = ["a", "s", "d", "f", "g", "h", "j", "k", "l"];
    assert_eq!(paths(9), singles);
    // One more than there are keys takes one key for two-letter labels, the last one.
    let ten = paths(10);
    assert_eq!(ten[..8], singles[..8]);
    assert_eq!(ten[8..], ["la", "ls"]);
    let many = paths(100);
    assert_eq!(many.len(), 100);
    for (at, label) in many.iter().enumerate() {
        assert!(label.chars().all(|it| "asdfghjkl".contains(it)), "{label}");
        let is_start = |other: &String| other.starts_with(label.as_str());
        assert_eq!(many.iter().filter(|it| is_start(it)).count(), 1, "{label}");
        assert!(at == 0 || many[at - 1].len() <= label.len(), "{many:?}");
    }
    // 81 labels of two letters aren't enough for 100, so the last ones have three.
    assert_eq!(many.iter().filter(|it| it.len() == 3).count(), 22);
}

fn press(quick: &mut QuickSelect, keys: &str) -> Vec<Outcome> {
    let outcomes = keys
        .chars()
        .flat_map(|typed| quick.key(KeyEvent::from(KeyCode::Char(typed))));
    outcomes.collect()
}

#[test]
fn a_label_copies_in_lowercase_and_pastes_in_capitals() {
    let paths: Vec<_> = (0..10).map(|at| format!("/p{at}")).collect();
    let source = lines(&paths.join("\n"));
    let start = || over(&source, 0, 0);

    let copy = |text: &str| vec![Outcome::Copy(text.to_owned()), Outcome::Leave];
    let paste = |text: &str| vec![Outcome::Paste(text.to_owned()), Outcome::Leave];
    assert_eq!(press(&mut start(), "s"), copy("/p1"));
    assert_eq!(press(&mut start(), "S"), paste("/p1"));
    assert_eq!(press(&mut start(), "ls"), copy("/p9"));
    assert_eq!(press(&mut start(), "LS"), paste("/p9"));
    // A capital anywhere in it says to paste.
    assert_eq!(press(&mut start(), "lS"), paste("/p9"));

    // As terminals with enhanced keys report a capital.
    let shifted = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::SHIFT);
    assert_eq!(start().key(shifted), paste("/p1"));
}

#[test]
fn keys_that_start_no_label_do_nothing_and_escape_leaves() {
    let paths: Vec<_> = (0..10).map(|at| format!("/p{at}")).collect();
    let mut quick = over(&lines(&paths.join("\n")), 0, 0);
    assert_eq!(press(&mut quick, "xq1"), []);
    let chord = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL);
    assert_eq!(quick.key(chord), []);
    assert_eq!(quick.typed(), "");
    assert_eq!(press(&mut quick, "L"), []);
    assert_eq!(quick.typed(), "l");
    // Nor does one that no label goes on with, which leaves what was typed.
    assert_eq!(press(&mut quick, "j"), []);
    assert_eq!(quick.typed(), "l");
    let escape = KeyEvent::from(KeyCode::Esc);
    assert_eq!(quick.key(escape), [Outcome::Leave]);
}
