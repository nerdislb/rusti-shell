use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rusti_ui::launcher::model::Target;
use rusti_ui::launcher::notes::{
    MAX_NOTE_FILE_BYTES, NoteSearchOutcome, open_note_action, search_notes,
};
use tempfile::tempdir;

#[test]
fn note_search_is_opt_in_and_disabled_when_no_folders_selected() {
    let cancel = AtomicBool::new(false);
    assert!(matches!(
        search_notes(&[], "secret", &cancel),
        NoteSearchOutcome::Disabled
    ));
}

#[test]
fn searches_only_selected_folders_and_keeps_full_paths_out_of_item_display() {
    let base = tempdir().expect("tempdir");
    let selected = base.path().join("selected-notes");
    let unselected = base.path().join("other-private-notes");
    let nested = selected.join("projects");
    fs::create_dir_all(&nested).expect("create selected/projects");
    fs::create_dir_all(&unselected).expect("create unselected");

    fs::write(
        selected.join("daily.md"),
        "# Daily Log\nCheck Umbriel blur and release checklist.\n",
    )
    .expect("write daily.md");
    fs::write(
        nested.join("rusti-plan.txt"),
        "Roadmap milestone v0.5.0 local notes checklist.\n",
    )
    .expect("write rusti-plan.txt");
    fs::write(
        selected.join(".hidden.md"),
        "hidden checklist must never appear\n",
    )
    .expect("write hidden");
    fs::write(
        selected.join("ignored.bin"),
        "checklist in non-note extension\n",
    )
    .expect("write non-note");
    fs::write(
        unselected.join("outside.md"),
        "outside checklist must never be indexed\n",
    )
    .expect("write outside");

    let cancel = AtomicBool::new(false);
    let NoteSearchOutcome::Completed { items, stats } =
        search_notes(std::slice::from_ref(&selected), "checklist", &cancel)
    else {
        panic!("expected Completed outcome");
    };

    assert_eq!(stats.scanned_roots, 1);
    assert_eq!(stats.scanned_files, 2);
    assert_eq!(items.len(), 2);

    // Display titles and details must stay relative and never expose full host prefix paths.
    let base_prefix = base.path().to_string_lossy();
    let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
    assert!(names.contains(&"daily.md"));
    assert!(names.contains(&"projects/rusti-plan.txt"));
    for item in &items {
        assert!(!item.name.contains(base_prefix.as_ref()));
        assert!(!item.detail.contains(base_prefix.as_ref()));
        assert!(item.detail.to_ascii_lowercase().contains("checklist"));
        assert!(matches!(item.target, Target::Note { .. }));
    }

    // Empty query lists notes by relative name without reading bodies.
    let NoteSearchOutcome::Completed {
        items: all_items, ..
    } = search_notes(std::slice::from_ref(&selected), "", &cancel)
    else {
        panic!("expected Completed for empty query");
    };
    assert_eq!(all_items.len(), 2);
    assert_eq!(all_items[0].name, "daily.md");
    assert_eq!(all_items[1].name, "projects/rusti-plan.txt");

    // Control characters in query produce empty results safely.
    let NoteSearchOutcome::Completed {
        items: bad_items, ..
    } = search_notes(std::slice::from_ref(&selected), "checklist\n", &cancel)
    else {
        panic!("expected Completed for control-char query");
    };
    assert!(bad_items.is_empty());
}

#[test]
fn rejects_links_that_escape_selected_folders_and_internal_symlink_loops() {
    let base = tempdir().expect("tempdir");
    let notes = base.path().join("notes");
    let outside = base.path().join("outside-secrets");
    let sub = notes.join("sub");
    fs::create_dir_all(&sub).expect("create sub");
    fs::create_dir_all(&outside).expect("create outside");

    fs::write(notes.join("local.md"), "needle inside selected folder\n").expect("write local");
    fs::write(outside.join("secret.md"), "needle leaked from outside\n").expect("write outside");

    // Escaping file symlink, escaping directory symlink, internal symlink loop, and symlinked root.
    symlink(outside.join("secret.md"), notes.join("escape-file.md")).expect("link outside file");
    symlink(&outside, notes.join("escape-dir")).expect("link outside dir");
    symlink(&notes, sub.join("loop-back")).expect("link loop");
    symlink(notes.join("local.md"), sub.join("internal-alias.md")).expect("link internal file");
    let linked_root = base.path().join("linked-root");
    symlink(&outside, &linked_root).expect("link root");

    let cancel = AtomicBool::new(false);
    let NoteSearchOutcome::Completed { items, stats } =
        search_notes(&[notes.clone(), linked_root.clone()], "needle", &cancel)
    else {
        panic!("expected Completed");
    };

    assert_eq!(stats.scanned_roots, 1);
    assert_eq!(stats.scanned_files, 1);
    assert!(
        stats.skipped_links >= 4,
        "expected escaping & loop links to be skipped, got {}",
        stats.skipped_links
    );
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].name, "notes/local.md");
    assert!(
        items[0].target
            == Target::Note {
                root: notes.clone(),
                path: notes.join("local.md"),
            }
    );

    // Direct activation must also refuse escaping symlinks, paths outside root, and symlinked roots.
    assert!(open_note_action(&notes, &notes.join("escape-file.md")).is_err());
    assert!(open_note_action(&notes, &outside.join("secret.md")).is_err());
    assert!(open_note_action(&linked_root, &linked_root.join("secret.md")).is_err());

    // Parent swap after listing must fail activation re-verification.
    let movable = notes.join("nested");
    fs::create_dir(&movable).expect("create nested");
    let movable_note = movable.join("entry.md");
    fs::write(&movable_note, "safe note\n").expect("write movable note");
    assert!(open_note_action(&notes, &movable_note).is_ok());
    let moved_out = base.path().join("moved-nested");
    fs::rename(&movable, &moved_out).expect("move dir outside");
    symlink(&moved_out, &movable).expect("replace subdir with escaping symlink");
    assert!(
        open_note_action(&notes, &movable_note).is_err(),
        "swapped parent symlink must be rejected on open"
    );
}

#[test]
fn handles_inaccessible_paths_fifos_binary_and_oversized_files_safely() {
    let base = tempdir().expect("tempdir");
    let valid = base.path().join("valid");
    let missing = base.path().join("does-not-exist");
    let file_as_dir = base.path().join("not-a-dir.md");
    let broken_link = base.path().join("broken-root");
    fs::create_dir_all(&valid).expect("create valid");
    fs::write(&file_as_dir, "plain file\n").expect("write file");
    symlink(base.path().join("nowhere"), &broken_link).expect("broken link");

    fs::write(valid.join("good.md"), "searchable token alpha\n").expect("write good.md");
    fs::write(valid.join("binary.md"), b"alpha \0 binary payload").expect("write binary.md");
    fs::write(
        valid.join("huge.md"),
        vec![b'a'; (MAX_NOTE_FILE_BYTES as usize) + 64],
    )
    .expect("write huge.md");

    // Create a named pipe (FIFO) with a `.md` extension to confirm non-blocking rejection.
    let fifo_path = valid.join("trap.md");
    let mkfifo_status = std::process::Command::new("mkfifo")
        .arg(&fifo_path)
        .status()
        .expect("run mkfifo");
    assert!(mkfifo_status.success(), "mkfifo fixture failed");

    // Optional chmod 000 fixture (skipped silently when running as root where DAC_OVERRIDE applies).
    let locked_dir = valid.join("locked-sub");
    fs::create_dir(&locked_dir).expect("create locked-sub");
    fs::write(locked_dir.join("hidden.md"), "alpha in locked dir\n").expect("write locked note");
    fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o000)).expect("chmod 000 dir");
    let locked_actually_denied = fs::read_dir(&locked_dir).is_err();

    let cancel = AtomicBool::new(false);
    let outcome = search_notes(
        &[
            missing.clone(),
            file_as_dir.clone(),
            broken_link.clone(),
            valid.clone(),
        ],
        "alpha",
        &cancel,
    );

    // Restore permissions so TempDir cleanup always succeeds.
    let _ = fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o700));

    let NoteSearchOutcome::Completed { items, stats } = outcome else {
        panic!("expected Completed even when other roots are inaccessible");
    };
    assert_eq!(stats.scanned_roots, 1);
    assert!(stats.skipped_inaccessible >= 3);
    assert!(stats.skipped_oversized_or_binary >= 2);
    if locked_actually_denied {
        assert_eq!(items.len(), 1);
    }
    assert!(items.iter().any(|i| i.name == "valid/good.md"));
    assert!(!items.iter().any(|i| i.name.ends_with("binary.md")));
    assert!(!items.iter().any(|i| i.name.ends_with("huge.md")));
    assert!(!items.iter().any(|i| i.name.ends_with("trap.md")));

    // Direct open on FIFO must fail immediately without blocking.
    assert!(open_note_action(&valid, &fifo_path).is_err());

    // When ALL configured folders are inaccessible, return Unavailable with a generic static string
    // (never leaking folder paths).
    let only_bad = search_notes(&[missing, file_as_dir, broken_link], "alpha", &cancel);
    match only_bad {
        NoteSearchOutcome::Unavailable(msg) => {
            assert!(!msg.contains(base.path().to_string_lossy().as_ref()));
        }
        _ => panic!("expected Unavailable when all configured folders are inaccessible"),
    }
}

#[test]
fn open_note_action_passes_hostile_filenames_as_one_literal_argument() {
    let base = tempdir().expect("tempdir");
    let root = base.path().join("notes");
    fs::create_dir(&root).expect("create root");
    let tricky = root.join("plan '2026' $(whoami); id $HOME.md");
    fs::write(&tricky, "hello\n").expect("write tricky note");

    let command = open_note_action(&root, &tricky).expect("valid note open action");
    assert_eq!(command.get_program(), "gio");
    let argv: Vec<_> = command.get_args().collect();
    assert_eq!(argv.len(), 2);
    assert_eq!(argv[0], "open");
    assert_eq!(argv[1], tricky.as_os_str());
}

#[tokio::test]
async fn cooperative_cancellation_aborts_note_search_promptly() {
    let base = tempdir().expect("tempdir");
    let root = base.path().join("bulk-notes");
    fs::create_dir(&root).expect("create bulk root");

    // Pre-cancelled flag exits immediately without scanning any files.
    fs::write(root.join("first.md"), "match token\n").expect("write first");
    let pre_cancel = AtomicBool::new(true);
    assert!(matches!(
        search_notes(std::slice::from_ref(&root), "token", &pre_cancel),
        NoteSearchOutcome::Cancelled
    ));

    // Create a large corpus so a background search can be cancelled mid-flight cleanly.
    let body = "lorem ipsum dolor sit amet\n".repeat(4000);
    for i in 0..400 {
        fs::write(root.join(format!("note-{i:04}.md")), &body).expect("write corpus note");
    }

    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    let dirs = vec![root];
    let worker = tokio::task::spawn_blocking(move || {
        search_notes(&dirs, "nonexistent-needle-xyz", &worker_cancel)
    });

    // Signal cancellation immediately and ensure the blocking search finishes promptly.
    cancel.store(true, Ordering::Release);
    let outcome = tokio::time::timeout(Duration::from_secs(3), worker)
        .await
        .expect("worker must finish promptly")
        .expect("worker must not panic");
    // Depending on OS cache speed the worker may have already finished or observed cancellation;
    // either way it returned promptly without hanging or panicking.
    assert!(matches!(
        outcome,
        NoteSearchOutcome::Cancelled | NoteSearchOutcome::Completed { .. }
    ));

    // Also verify a pre-set shared Arc<AtomicBool> is deterministically observed as Cancelled.
    let deterministic_cancel = Arc::new(AtomicBool::new(true));
    let det_clone = Arc::clone(&deterministic_cancel);
    let det_dirs = vec![base.path().join("bulk-notes")];
    let det_outcome =
        tokio::task::spawn_blocking(move || search_notes(&det_dirs, "lorem", &det_clone))
            .await
            .expect("join deterministic worker");
    assert!(matches!(det_outcome, NoteSearchOutcome::Cancelled));
}

#[test]
fn depth_limit_only_prunes_deep_branch_without_aborting_siblings_or_other_roots() {
    let base = tempdir().expect("tempdir");
    let root_a = base.path().join("alpha");
    let root_b = base.path().join("beta");

    // Create a depth-7 directory inside root_a alongside a sibling directory and a second root.
    let deep = root_a.join("d1/d2/d3/d4/d5/d6/d7");
    let sibling = root_a.join("sibling");
    fs::create_dir_all(&deep).expect("create deep dir");
    fs::create_dir_all(&sibling).expect("create sibling dir");
    fs::create_dir_all(&root_b).expect("create root_b");

    fs::write(deep.join("too-deep.md"), "marker deep\n").expect("write deep note");
    fs::write(sibling.join("sib.md"), "marker sibling\n").expect("write sibling note");
    fs::write(root_b.join("second.md"), "marker second root\n").expect("write root_b note");

    let cancel = AtomicBool::new(false);
    let NoteSearchOutcome::Completed { items, stats } =
        search_notes(&[root_a, root_b], "marker", &cancel)
    else {
        panic!("expected Completed");
    };

    assert!(stats.truncated, "depth cap should mark stats.truncated");
    assert_eq!(stats.scanned_roots, 2);
    let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
    assert!(
        names.contains(&"alpha/sibling/sib.md"),
        "sibling directory must still be searched: {names:?}"
    );
    assert!(
        names.contains(&"beta/second.md"),
        "second root must still be searched: {names:?}"
    );
    assert!(
        !names.iter().any(|n| n.ends_with("too-deep.md")),
        "depth-7 file must remain pruned"
    );
}

#[test]
fn skips_invalid_utf8_files_rejects_symlinked_ancestors_and_handles_multibyte_queries() {
    let base = tempdir().expect("tempdir");
    let real_parent = base.path().join("real-parent");
    let notes = real_parent.join("notes");
    fs::create_dir_all(&notes).expect("create notes");

    // Invalid UTF-8 without NUL bytes must be skipped safely.
    fs::write(notes.join("bad-utf8.md"), [0xff, 0xfe, 0x80, b'a']).expect("write bad utf8");
    // Multi-byte UTF-8 note (> 100 chars) to test character-vs-byte query alignment.
    let repeated_umlaut = "ü".repeat(150); // 150 chars, 300 bytes (> 256 bytes!)
    fs::write(
        notes.join("umlaut.md"),
        format!("Prefix {repeated_umlaut} suffix\n"),
    )
    .expect("write umlaut");

    let cancel = AtomicBool::new(false);
    let NoteSearchOutcome::Completed { items, stats } =
        search_notes(std::slice::from_ref(&notes), &repeated_umlaut, &cancel)
    else {
        panic!("expected Completed");
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].name, "umlaut.md");
    assert!(
        stats.skipped_oversized_or_binary >= 1,
        "invalid UTF-8 file must be counted as skipped_oversized_or_binary"
    );

    // Symlinked ancestor directory of a configured root must be rejected in both search and open.
    let linked_parent = base.path().join("linked-parent");
    symlink(&real_parent, &linked_parent).expect("create ancestor symlink");
    let root_via_link = linked_parent.join("notes");
    assert!(matches!(
        search_notes(std::slice::from_ref(&root_via_link), "Prefix", &cancel),
        NoteSearchOutcome::Unavailable(_)
    ));
    assert!(open_note_action(&root_via_link, &root_via_link.join("umlaut.md")).is_err());
}
