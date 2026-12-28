use super::*;
use crate::testing::Folder;
use crate::tools::grep::grep;
use serde_json::json;

fn folder() -> Folder {
    filled(Folder::new())
}

fn filled(dir: Folder) -> Folder {
    std::fs::create_dir_all(dir.join("src/deep")).unwrap();
    std::fs::write(dir.join("src/a.kt"), "class A\nfun a() = 1\n").unwrap();
    std::fs::write(dir.join("src/deep/b.kt"), "class B\n").unwrap();
    std::fs::write(dir.join("notes.md"), "one\ntwo\nthree\n").unwrap();
    dir
}

#[test]
fn a_text_for_the_model_counts_by_its_real_place_and_by_who_named_it() {
    let root = Folder::new();
    let at = |path: &str| root.join(path);
    let link = |target: &str, name: &str| std::os::unix::fs::symlink(at(target), at(name)).unwrap();
    // The home folder is hidden, and the work folder in it is shown.
    for folder in ["home/user/skills/own", "home/work/dev"] {
        std::fs::create_dir_all(at(folder)).unwrap();
    }
    for (file, text) in
        [("home/secret.txt", "the secret"), ("home/user/skills/own/SKILL.md", "of the user"), ("home/work/plain.md", "plain"), ("home/work/dev/SKILL.md", "in work")]
    {
        std::fs::write(at(file), text).unwrap();
    }
    link("home/secret.txt", "home/work/planted.md");
    // Links that the user made in the hidden folder: to another hidden folder, and to the work folder.
    link("home/user/skills", "home/user/more");
    link("home/work/dev", "home/user/skills/dev");
    // A link of the work folder to a hidden folder.
    link("home/user/skills", "home/work/taken");
    link("home/work/loop.md", "home/work/loop.md");
    std::os::unix::fs::symlink("/proc/self/environ", at("home/work/keys.md")).unwrap();
    assert!(std::process::Command::new("mkfifo").arg(at("home/work/pipe.md")).status().unwrap().success());
    let view = View::new(&[at("home")], &[at("home/work")]);
    let text = |path: &str, named| text_for_model(&view, &at(path), named);
    let cases = [
        ("a file of the work folder", "home/work/plain.md", Named::ByProject, Some("plain")),
        ("a link of the work folder to a hidden file", "home/work/planted.md", Named::ByProject, None),
        ("the same link, named by the user", "home/work/planted.md", Named::ByUser, None),
        ("a hidden file of the user", "home/user/skills/own/SKILL.md", Named::ByUser, Some("of the user")),
        ("a hidden file that the project names", "home/user/skills/own/SKILL.md", Named::ByProject, None),
        ("through a link that lies in a hidden folder", "home/user/more/own/SKILL.md", Named::ByUser, Some("of the user")),
        ("a hidden link to the work folder", "home/user/skills/dev/SKILL.md", Named::ByUser, Some("in work")),
        ("through a link of the work folder to a hidden folder", "home/work/taken/own/SKILL.md", Named::ByUser, None),
        ("a link to itself", "home/work/loop.md", Named::ByUser, None),
        ("a pipe, which a read of would wait for", "home/work/pipe.md", Named::ByProject, None),
        ("a folder", "home/work/dev", Named::ByProject, None),
        ("a link to the variables of this process", "home/work/keys.md", Named::ByProject, None),
        ("no file", "home/work/none.md", Named::ByUser, None),
    ];
    for (name, path, named, expected) in cases {
        assert_eq!(text(path, named).as_deref(), expected, "{name}");
    }
    // A command puts a link in the place of the file of the work folder that the hidden link leads to.
    std::fs::remove_file(at("home/work/dev/SKILL.md")).unwrap();
    link("home/secret.txt", "home/work/dev/SKILL.md");
    assert_eq!(text("home/user/skills/dev/SKILL.md", Named::ByUser), None, "a link in a folder that the commands see leads to a hidden file");
    // Without a hidden folder, each file counts, but never one of /proc, and a long one gives its start.
    let open = View::default();
    assert_eq!(text_for_model(&open, &at("home/work/planted.md"), Named::ByProject).as_deref(), Some("the secret"));
    assert_eq!(text_for_model(&open, &at("home/work/keys.md"), Named::ByProject), None);
    std::fs::write(at("home/work/long.md"), "x".repeat(300_000)).unwrap();
    let long = text_for_model(&open, &at("home/work/long.md"), Named::ByProject).unwrap();
    assert!(long.starts_with("xxx") && long.ends_with("x\n[cut here: this file is longer than 262144 bytes, and only its start is read]\n"), "{}", long.get(262_100..).unwrap());
    assert_eq!(long.matches('x').count(), 262_144);
    // Text that is not UTF-8 counts by its bytes, and a character at the cut goes whole.
    std::fs::write(at("home/work/latin.md"), vec![0xe4; 200_000]).unwrap();
    assert!(!text_for_model(&open, &at("home/work/latin.md"), Named::ByProject).unwrap().contains("[cut here"), "a file below the limit is not cut");
    std::fs::write(at("home/work/wide.md"), format!("x{}", "\u{e4}".repeat(140_000))).unwrap();
    let wide = text_for_model(&open, &at("home/work/wide.md"), Named::ByProject).unwrap();
    assert!(wide.contains("\u{e4}\n[cut here") && !wide.contains('\u{fffd}'), "no half character at the cut");
    std::fs::write(at("home/work/full.md"), "y".repeat(262_144)).unwrap();
    assert_eq!(text_for_model(&open, &at("home/work/full.md"), Named::ByProject).map(|text| text.len()), Some(262_144), "a file of just the most bytes comes whole");
    assert_eq!(
        [no_text(false, true, true), no_text(true, false, false), no_text(true, true, false), no_text(true, false, true)].map(|why| why.is_none()),
        [false, false, true, true]
    );
}

#[test]
fn a_link_of_the_system_on_the_way_is_no_choice_of_a_command() {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid takes no argument and cannot fail.
    let me = unsafe { libc::geteuid() };
    let root = Folder::new();
    std::fs::create_dir_all(root.join("seen")).unwrap();
    std::fs::write(root.join("file.txt"), "x").unwrap();
    std::os::unix::fs::symlink(root.join("file.txt"), root.join("seen/link.txt")).unwrap();
    let view = View::new(&[root.join("hidden")], &[]);
    assert_eq!(view.own_way(&root.join("seen/link.txt")), None, "a link of this user in a folder that the commands see");
    assert_eq!(view.own_way(&root.join("file.txt")), Some(root.join("file.txt")), "no link on the way");
    // Many systems have /bin as a link of root. A test that runs as root owns it too, so it proves nothing there.
    let system = std::fs::symlink_metadata("/bin").ok().filter(|meta| meta.file_type().is_symlink() && meta.uid() == 0 && me != 0);
    if system.is_some() {
        assert_eq!(view.own_way(Path::new("/bin")), std::fs::canonicalize("/bin").ok(), "a link of root, which no command can have made");
    }
}

#[test]
fn the_file_tools_read_nothing_of_proc() {
    let dir = folder();
    for path in ["/proc/self/status", "/proc/self/environ", "/proc/version"] {
        let refused = format!("{:#}", read(&dir, &View::default(), &json!({"file_path": path}), 0, 0).unwrap_err());
        assert!(refused.contains("do not read /proc"), "{path}: {refused}");
    }
    std::os::unix::fs::symlink("/proc/self/status", dir.join("status.txt")).unwrap();
    assert!(read(&dir, &View::default(), &json!({"file_path": "status.txt"}), 0, 0).is_err(), "a link to it");
}

#[test]
fn missing_folders_are_made_only_in_a_writable_place_and_through_no_link() {
    let root = Folder::new();
    let (work, elsewhere) = (root.join("work"), root.join("elsewhere"));
    for folder in [&work, &elsewhere] {
        std::fs::create_dir_all(folder).unwrap();
    }
    let places = Places { view: &View::default(), work: &work, tmp: None, sandboxed: true, writable: true };
    make_folders(&work.join("a/b/c"), &places).unwrap();
    assert!(work.join("a/b/c").is_dir());
    make_folders(&work.join("a/b/c"), &places).unwrap();
    // A link of the work folder that leads out: no folder is made behind it.
    std::os::unix::fs::symlink(&elsewhere, work.join("out")).unwrap();
    assert!(make_folders(&work.join("out/x/y"), &places).is_err());
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0, "nothing was made where the link leads");
    let written = write(&work, &places, &json!({"file_path": "new/deep/file.txt", "content": "text"})).unwrap();
    assert!(written.contains("Created file") && std::fs::read_to_string(work.join("new/deep/file.txt")).unwrap() == "text", "{written}");
}

#[test]
fn a_read_of_several_files_stays_below_the_budget_of_a_call() {
    let dir = folder();
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(dir.join(name), "0123456789\n".repeat(100)).unwrap();
    }
    let all = read(&dir, &View::default(), &json!({"paths": ["a.txt", "b.txt", "c.txt"]}), 0, 0).unwrap();
    assert!(all.contains("c.txt</path>") && !all.contains("[cut:"), "without a budget the call gives all files");
    let cut = read(&dir, &View::default(), &json!({"paths": ["a.txt", "b.txt", "c.txt"]}), 0, 2000).unwrap();
    assert!(cut.chars().count() < 2200 && cut.contains("[cut: the answer reached 2000 characters") && cut.ends_with("and these files in another call: c.txt]"), "{cut}");
    let one = read(&dir, &View::default(), &json!({"file_path": "a.txt"}), 0, 500).unwrap();
    assert!(!one.contains("[cut:"), "the budget of a call is for several files");
}

#[test]
fn read_shows_numbered_lines_and_where_to_go_on() {
    let dir = folder();
    let out = read(&dir, &View::default(), &json!({"file_path": "notes.md", "offset": 2, "limit": 1}), 0, 0).unwrap();
    assert!(out.contains("<content>\n2: two\n(lines 2-2 of 3. Read on with offset=3)\n</content>"), "{out}");
    let many = read(&dir, &View::default(), &json!({"paths": ["notes.md", "src/a.kt", "missing.txt"]}), 0, 0).unwrap();
    assert!(many.contains("3: three\n(end of file, 3 lines)") && many.contains("2: fun a() = 1"), "{many}");
    assert!(many.contains("<error>cannot read") && many.contains("not found"), "a missing file among others");
    assert!(read(&dir, &View::default(), &json!({"file_path": "missing.txt"}), 0, 0).is_err());
    let fifo = dir.join("fifo");
    assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
    let refused = read(&dir, &View::default(), &json!({"file_path": "fifo"}), 0, 0).unwrap_err().to_string();
    assert!(refused.contains("not a regular file"), "a FIFO would block the read: {refused}");
    assert!(read(&dir, &View::default(), &json!({"file_path": "/dev/zero"}), 0, 0).unwrap_err().to_string().contains("not a regular file"));
}

#[test]
fn a_read_without_limit_gives_the_lines_of_its_budget_and_says_how_to_go_on() {
    let dir = folder();
    let long: String = (1..=500).map(|n| format!("line number {n}\n")).collect();
    std::fs::write(dir.join("long.txt"), &long).unwrap();
    let read_with = |args: Value, budget| read(&dir, &View::default(), &args, budget, 0).unwrap();
    // The budget counts the numbered lines that the model gets, and a line is never split.
    let part = read_with(json!({"file_path": "long.txt"}), 200);
    let shown = part.lines().filter(|l| l.contains(": line number")).count();
    assert!((10..=15).contains(&shown) && part.contains(&format!("{shown}: line number {shown}\n")), "{part}");
    assert!(part.contains(&format!("(lines 1-{shown} of 500: a read without limit gives 200 bytes")) && part.contains(&format!("read on with offset={}", shown + 1)), "{part}");
    assert!(part.contains("Set whole only when you need every line"), "{part}");
    let on = read_with(json!({"file_path": "long.txt", "offset": 400}), 200);
    assert!(on.contains("400: line number 400") && on.contains("(lines 400-"), "{on}");
    let limited = read_with(json!({"file_path": "long.txt", "limit": 300}), 200);
    assert!(limited.contains("300: line number 300") && limited.contains("(lines 1-300 of 500. Read on with offset=301)"), "{limited}");
    for whole in [read_with(json!({"file_path": "long.txt", "whole": true}), 200), read_with(json!({"file_path": "long.txt"}), 0)] {
        assert!(whole.contains("500: line number 500\n(end of file, 500 lines)"), "{whole}");
    }
    let many = read_with(json!({"paths": ["long.txt", "notes.md"]}), 200);
    assert!(many.contains("of 500: a read without limit") && many.contains("3: three\n(end of file, 3 lines)"), "{many}");
    // A first line longer than the budget still comes, so a read always moves on.
    std::fs::write(dir.join("wide.txt"), format!("{}\nshort\n", "x".repeat(500))).unwrap();
    let wide = read_with(json!({"file_path": "wide.txt"}), 200);
    assert!(wide.contains("1: xxx") && wide.contains("(lines 1-1 of 2"), "{wide}");
}

#[test]
fn edit_needs_one_match_unless_all() {
    let dir = folder();
    std::fs::write(dir.join("x.txt"), "a a").unwrap();
    let places = Places { view: &View::default(), work: &dir, tmp: None, sandboxed: false, writable: true };
    let replace = |old: &str, all: Option<bool>| edit(&dir, &places, &json!({"file_path": "x.txt", "old_string": old, "new_string": "b", "replace_all": all}));
    assert!(replace("a", None).is_err() && replace("a", Some(false)).is_err());
    replace("a", Some(true)).unwrap();
    assert_eq!(std::fs::read_to_string(dir.join("x.txt")).unwrap(), "b b");
    assert!(replace("zzz", None).is_err());
}

#[test]
fn the_view_of_a_sandbox_shows_the_folders_that_its_commands_see_as_tmp() {
    let root = folder();
    let home = root.join("home");
    let (room, other) = (home.join(".cache/rooms/w-1"), home.join(".cache/rooms/w-2"));
    for place in [room.join("tmp/crewhand-out"), room.join("var-tmp"), other.join("tmp"), home.join(".ssh")] {
        std::fs::create_dir_all(&place).unwrap();
    }
    std::fs::write(room.join("tmp/crewhand-out/out-0001.txt"), "kept output\n").unwrap();
    let sandbox =
        crate::config::Sandbox { hidden: vec![home.clone()], tmp_dir: Some(room.join("tmp")), var_tmp_dir: Some(room.join("var-tmp")), ..crate::config::Sandbox::default() };
    let view = View::of(&sandbox);
    assert!(view.shows(&room.join("tmp/crewhand-out/out-0001.txt")), "a kept output of the worker");
    assert!(view.shows(&room.join("var-tmp/image.tar")));
    assert!(!view.shows(&other.join("tmp/x")) && !view.shows(&home.join(".ssh/id")), "the rest of the hidden folder stays hidden");
    std::os::unix::fs::symlink(home.join(".ssh"), room.join("tmp/keys")).unwrap();
    assert!(!view.shows(&room.join("tmp/keys/id")), "a link from the /tmp of the worker into the hidden folder");
    let reader = View::of(&crate::config::Sandbox { tmp_dir: None, var_tmp_dir: None, ..sandbox });
    assert!(!reader.shows(&room.join("tmp/crewhand-out/out-0001.txt")), "without an own /tmp nothing changes");
}

#[test]
fn the_file_tools_keep_out_of_hidden_folders_also_through_links_and_walks() {
    let root = folder();
    let (home, work) = (root.join("home"), root.join("home/work"));
    let ssh = home.join(".ssh");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&ssh).unwrap();
    std::fs::write(ssh.join("id"), "SECRET-KEY\n").unwrap();
    std::fs::write(work.join("a.txt"), "plain\n").unwrap();
    let view = View::new(std::slice::from_ref(&home), std::slice::from_ref(&work));
    // An own /tmp, so that the /tmp of the computer, where this test runs, is not writable.
    let own = root.join("own-tmp");
    std::fs::create_dir_all(&own).unwrap();
    let places = |view| Places { work: &work, tmp: Some(&own), sandboxed: true, writable: true, view };
    // A link in the work folder to a hidden file: read refuses it, and a walk skips it.
    std::os::unix::fs::symlink(ssh.join("id"), work.join("link")).unwrap();
    assert!(format!("{:#}", read(&work, &view, &json!({"file_path": "link"}), 0, 0).unwrap_err()).contains("hides"));
    assert_eq!(grep(&work, &view, &json!({"pattern": "SECRET"})).unwrap(), "No matches found");
    assert_eq!(grep(&work, &view, &json!({"pattern": "SECRET", "path": root.to_str().unwrap()})).unwrap(), "No matches found");
    assert_eq!(glob(&work, &view, &json!({"pattern": "id", "path": root.to_str().unwrap()})).unwrap(), "No files found");
    // A link to a file in the hidden folder that does not exist yet: no write creates it.
    std::os::unix::fs::symlink(ssh.join("authorized_keys"), work.join("dangling")).unwrap();
    assert!(write(&work, &places(&view), &json!({"file_path": "dangling", "content": "key"})).is_err());
    assert!(!ssh.join("authorized_keys").exists());
    // Without a view, a dangling link still leads no write out of the work folder.
    std::os::unix::fs::symlink(root.join("outside.txt"), work.join("out")).unwrap();
    assert!(write(&work, &places(&View::default()), &json!({"file_path": "out", "content": "x"})).is_err());
    assert!(!root.join("outside.txt").exists());
    // The shown folder stays open, and a chain of links resolves to its end.
    assert!(read(&work, &view, &json!({"file_path": "a.txt"}), 0, 0).unwrap().contains("plain"));
    std::os::unix::fs::symlink(work.join("link"), work.join("link2")).unwrap();
    assert_eq!(resolved(&work.join("link2")), Some(ssh.join("id")));
    assert!(grep(&work, &view, &json!({"pattern": "plain", "path": root.to_str().unwrap()})).unwrap().contains("a.txt"));
}

#[test]
fn a_search_names_a_hidden_place_and_goes_through_one_that_holds_a_shown_folder() {
    let root = folder();
    let (home, work) = (root.join("home"), root.join("home/work"));
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(home.join(".ssh/id.txt"), "plain key\n").unwrap();
    std::fs::write(work.join("a.txt"), "plain\n").unwrap();
    let view = View::new(std::slice::from_ref(&home), std::slice::from_ref(&work));
    let find = |path: &str| glob(&work, &view, &json!({"pattern": "*.txt", "path": path})).map_err(|e| format!("{e:#}"));
    let search = |path: &str| grep(&work, &view, &json!({"pattern": "plain", "path": path, "output": "files"})).map_err(|e| format!("{e:#}"));
    for hidden in ["../.ssh", "../.ssh/id.txt"] {
        assert!(find(hidden).unwrap_err().contains("hides"), "{hidden}");
        assert!(search(hidden).unwrap_err().contains("hides"), "{hidden}");
    }
    for above in ["..", home.to_str().unwrap()] {
        assert_eq!(find(above).unwrap(), "work/a.txt");
        assert_eq!(search(above).unwrap(), "1 match in 1 file:\n\nwork/a.txt: 1");
    }
}

#[test]
fn a_write_goes_through_no_link_and_the_deepest_folder_of_the_view_decides() {
    let root = folder();
    let (home, work) = (root.join("home"), root.join("home/work"));
    let (ssh, secrets) = (home.join(".ssh"), work.join(".secrets"));
    for dir in [&ssh, &secrets] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(secrets.join("token"), "TOKEN\n").unwrap();
    let view = View::new(&[home.clone(), secrets.clone()], std::slice::from_ref(&work));
    let own = root.join("own-tmp");
    std::fs::create_dir_all(&own).unwrap();
    let places = Places { work: &work, tmp: Some(&own), sandboxed: true, writable: true, view: &view };
    // A link at the end of the path is not written through, also to a file of the work folder.
    std::fs::write(work.join("a.txt"), "a\n").unwrap();
    std::os::unix::fs::symlink(work.join("a.txt"), work.join("to-a")).unwrap();
    let refused = write(&work, &places, &json!({"file_path": "to-a", "content": "x"})).unwrap_err();
    assert!(format!("{refused:#}").contains("is a link"), "{refused:#}");
    assert_eq!(std::fs::read_to_string(work.join("a.txt")).unwrap(), "a\n");
    // A folder that is a link into the hidden folder: its real place decides.
    std::os::unix::fs::symlink(&ssh, work.join("dir")).unwrap();
    assert!(write(&work, &places, &json!({"file_path": "dir/authorized_keys", "content": "key"})).is_err());
    assert!(!ssh.join("authorized_keys").exists());
    // A hidden folder in a shown one stays hidden.
    assert!(read(&work, &view, &json!({"file_path": ".secrets/token"}), 0, 0).is_err());
    assert!(!view.shows(&secrets.join("token")) && view.shows(&work.join("a.txt")));
    // A chain of more links than resolved follows counts as hidden, and is no place to write.
    let mut target = work.join("a.txt");
    for n in 0..=MOST_LINKS {
        let link = work.join(format!("l{n}"));
        std::os::unix::fs::symlink(&target, &link).unwrap();
        target = link;
    }
    assert_eq!(resolved(&target), None);
    assert!(!view.shows(&target) && may_write(&target, &places).is_err());
}

#[test]
fn a_read_takes_an_offset_and_a_limit_of_any_size() {
    let dir = folder();
    let part = |offset: f64, limit: Option<f64>| read(&dir, &View::default(), &serde_json::json!({"file_path": "notes.md", "offset": offset, "limit": limit}), 0, 0).unwrap();
    let rest = part(2.0, Some(1e30));
    assert!(rest.contains("\n2: two\n3: three\n") && !rest.contains("1: one"), "{rest}");
    for (offset, limit) in [(1e30, None), (1e30, Some(1.0)), (1e30, Some(1e30)), (4.0, Some(1e30))] {
        assert!(part(offset, limit).contains("is past the end: the file has 3 lines"), "{offset} {limit:?}");
    }
    assert!(part(-5.0, Some(-5.0)).contains("\n1: one\n(lines 1-1 of 3."), "the first line at least");
}

#[test]
fn glob_names_a_folder_that_it_cannot_search() {
    let dir = folder();
    std::fs::write(dir.join("a.txt"), "x\n").unwrap();
    std::fs::create_dir(dir.join("empty")).unwrap();
    let find = |path: &str| glob(&dir, &View::default(), &serde_json::json!({"pattern": "*.txt", "path": path})).map_err(|e| format!("{e:#}"));
    assert!(find("gone").unwrap_err().contains("not found"));
    assert!(find("a.txt/below").unwrap_err().contains("cannot read"));
    assert!(find("a.txt").unwrap_err().contains("is a file, not a folder"));
    assert_eq!(find("empty").unwrap(), "No files found");
    assert!(find(".").unwrap().contains("a.txt"));
}

#[test]
fn writes_stay_in_the_work_folder_and_tmp() {
    let dir = filled(Folder::named(&Path::new(env!("CARGO_MANIFEST_DIR")).join("target"), "test"));
    let work = dir.join("src");
    let places = Places { view: &View::default(), work: &work, tmp: None, sandboxed: false, writable: true };
    let ok = |p: &str| may_write(&resolve(&work, p), &places).is_ok();
    assert!(ok("new/file.kt") && ok("a.kt") && ok("/tmp/x/y.txt"));
    assert!(!ok("../notes.md"), "a parent folder");
    assert!(!ok("/etc/passwd") && !ok("new/../../notes.md"));
    std::os::unix::fs::symlink(&dir, work.join("out")).unwrap();
    assert!(!ok("out/notes.md"), "a link that leads out");
    assert!(may_write(&resolve(&work, "a.kt"), &Places { writable: false, ..places }).is_err(), "a read-only session");
    // With an own /tmp of the worker, that folder is writable and the /tmp of the computer is not.
    let own = dir.join("own-tmp");
    std::fs::create_dir_all(&own).unwrap();
    let with_own = Places { view: &View::default(), work: &work, tmp: Some(&own), sandboxed: true, writable: true };
    assert!(may_write(&own.join("x/y.txt"), &with_own).is_ok());
    assert!(may_write(Path::new("/tmp/crewhand-not-own.txt"), &with_own).is_err());
    // In a sandbox without an own /tmp, the commands have a /tmp of their own. So the /tmp of the
    // computer is no place of the file tools, by no way that leads there.
    let closed = Places { view: &View::default(), work: &work, tmp: None, sandboxed: true, writable: true };
    std::os::unix::fs::symlink("/tmp", work.join("to-tmp")).unwrap();
    let up = "../".repeat(work.components().count());
    for path in ["/tmp/crewhand-closed.txt".to_string(), "to-tmp/crewhand-closed.txt".to_string(), format!("{up}tmp/crewhand-closed.txt")] {
        let refused = may_write(&resolve(&work, &path), &closed).unwrap_err().to_string();
        assert!(refused.ends_with("is writable."), "{path}: {refused}");
    }
    assert!(may_write(&resolve(&work, "a.kt"), &closed).is_ok());
}

#[test]
fn glob_and_grep_find_at_any_depth() {
    let dir = folder();
    let found = glob(&dir, &View::default(), &json!({"pattern": "*.kt"})).unwrap();
    assert!(found.contains("src/a.kt") && found.contains("src/deep/b.kt"), "{found}");
    assert_eq!(glob(&dir, &View::default(), &json!({"pattern": "src/*.kt"})).unwrap(), "src/a.kt");
    let long = format!("needle {}", "\u{e4}".repeat(1500));
    std::fs::write(dir.join("long.md"), &long).unwrap();
    let hit = grep(&dir, &View::default(), &json!({"pattern": "needle", "path": "long.md"})).unwrap();
    let shown = hit.lines().find(|l| l.contains("needle")).unwrap();
    assert!(shown.ends_with(" (line truncated)") && shown.len() > 1900 && shown.len() < 2100, "{}", shown.len());
    std::fs::remove_file(dir.join("long.md")).unwrap();
    let found = grep(&dir, &View::default(), &json!({"pattern": "^class [AB]", "include": "*.kt"})).unwrap();
    assert!(found.starts_with("2 matches:") && found.contains("src/a.kt\n1: class A"), "{found}");
    std::fs::write(dir.join("p.png"), b"\x89PNG\r\n\x1a\nrest").unwrap();
    assert!(read_image(&dir, &View::default(), &json!({"file_path": "p.png"})).unwrap().1.starts_with("data:image/png;base64,"));
    assert!(read_image(&dir, &View::default(), &json!({"file_path": "notes.md"})).is_err());
    assert_eq!(grep(&dir, &View::default(), &json!({"pattern": "nothing-here"})).unwrap(), "No matches found");
}

fn git(dir: &Path, args: &[&str]) {
    let ok = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap().status.success();
    assert!(ok, "git {args:?}");
}

#[test]
fn a_folder_that_git_ignores_is_searched_whole() {
    let dir = folder();
    git(&dir, &["init", "-q"]);
    std::fs::write(dir.join(".gitignore"), "build/\nvendor/\n").unwrap();
    std::fs::create_dir_all(dir.join("build/gen/deep")).unwrap();
    std::fs::write(dir.join("build/gen/deep/c.kt"), "class C\n").unwrap();
    std::fs::create_dir_all(dir.join("vendor/lib")).unwrap();
    std::fs::write(dir.join("vendor/lib/d.kt"), "class D\n").unwrap();
    // The work folder inside an ignored folder, and a path into one from the top of the repository.
    let found = grep(&dir.join("build"), &View::default(), &json!({"pattern": "^class"})).unwrap();
    assert!(found.contains("gen/deep/c.kt\n1: class C"), "{found}");
    assert_eq!(glob(&dir.join("build/gen"), &View::default(), &json!({"pattern": "*.kt"})).unwrap(), "deep/c.kt");
    let found = grep(&dir, &View::default(), &json!({"pattern": "^class", "path": "vendor/lib"})).unwrap();
    assert!(found.contains("d.kt\n1: class D"), "{found}");
    let found = grep(&dir, &View::default(), &json!({"pattern": "^class"})).unwrap();
    assert!(found.starts_with("2 matches:") && !found.contains("class C") && !found.contains("class D"), "{found}");
}

#[test]
fn files_come_in_the_order_of_their_paths() {
    let names = ["z.txt", "m/b.txt", "a.txt", "m/a.txt", "k.txt", "b/z.txt", "y.txt", "c.txt", "a-b.txt", "a/x.txt"];
    let mut sorted = names.to_vec();
    // By the parts of the path: a/x.txt before a-b.txt.
    sorted.sort_by(|a, b| Path::new(a).cmp(Path::new(b)));
    let check = |dir: &Path| {
        let found = grep(dir, &View::default(), &json!({"pattern": "hit"})).unwrap();
        let shown: Vec<&str> = found.lines().filter(|l| l.ends_with(".txt")).collect();
        assert_eq!(shown, sorted, "{found}");
    };
    // Outside a repository, in a repository with tracked and untracked files, and in an ignored folder.
    let plain = folder();
    let repo = folder();
    git(&repo, &["init", "-q"]);
    let ignored = repo.join("out");
    std::fs::write(repo.join(".gitignore"), "out/\n").unwrap();
    for dir in [&plain, &repo, &ignored] {
        std::fs::remove_dir_all(dir.join("src")).ok();
        std::fs::remove_file(dir.join("notes.md")).ok();
        for name in names.iter().rev() {
            std::fs::create_dir_all(dir.join(name).parent().unwrap()).unwrap();
            std::fs::write(dir.join(name), "hit\n").unwrap();
        }
    }
    git(&repo, &["add", "z.txt", "k.txt", "m/b.txt"]);
    check(&plain);
    check(&repo);
    check(&ignored);
}
