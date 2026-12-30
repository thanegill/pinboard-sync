use super::*;
use crate::test_support::{parse_cli, stored_at, strings, tag_list};
use crate::timefmt::from_unix;

/// The settings `flags` give on the command line.
fn flags(flags: &[&str]) -> Result<ImportSettings> {
    let command = ["saved-bookmark-sync", "import", "--from", "a", "--to", "b"];
    let cli = parse_cli(command.iter().chain(flags).copied())?;
    let crate::cli::Command::Import(cmd) = cli.command else {
        panic!("not an import");
    };
    cmd.mapping.settings()
}

fn table(toml: &str) -> ImportSettings {
    toml::from_str(toml).unwrap()
}

fn mapping(toml: &str) -> Mapping {
    Mapping::new(&[&table(toml)], NoteField::Notes).unwrap()
}

#[test]
fn with_nothing_set_a_bookmark_stays_as_it_is() {
    let bookmark = Bookmark {
        tags: tag_list(&["reddit", "b"]),
        timestamp: from_unix(1),
        public: true,
        read_later: true,
        ..stored_at("https://a.test/")
    };
    let mapping = mapping("");
    assert_eq!(mapping.apply(bookmark.clone()), (bookmark, None));
    assert_eq!(
        mapping.lines(QuoteStyle::Markdown),
        [
            "href -> url: as it is, but spelled as a browser would",
            "description -> title: as it is",
            "extended -> notes: quotes as Markdown",
            "tags -> tag_names: as they are",
            "time -> date_added: as it is",
            "shared -> shared: as it is, but not with a tag starting with `.`",
            "toread -> unread: as it is",
        ]
    );
    let description = Mapping::new(&[], NoteField::Description).unwrap();
    assert_eq!(description.note, NoteTarget::Description);
}

/// A flag beats the entry, and the entry the defaults, one key at a time and a list whole.
#[test]
fn each_key_comes_from_the_first_that_sets_it() {
    let entry = table("add_tags = [\"entry\"]\npublic = \"never\"");
    let defaults = table("add_tags = [\"defaults\"]\ndate = \"now\"\npublic = \"always\"");
    let with = |given: &[&str]| {
        Mapping::new(
            &[&flags(given).unwrap(), &entry, &defaults],
            NoteField::Notes,
        )
        .unwrap()
    };
    let resolved = with(&[]);
    assert_eq!(resolved.add, ["entry"]);
    assert_eq!(
        (resolved.public, resolved.date),
        (Sharing::Never, Date::Now)
    );
    let resolved = with(&["--add-tag", "x", "--add-tag", "y", "--public", "keep"]);
    assert_eq!(resolved.add, ["x", "y"]);
    assert_eq!(resolved.public, Sharing::Keep);
    assert_eq!(with(&["--add-tag", ""]).add, Vec::<String>::new());
    let resolved = with(&["--rename-tag", "a=b", "--rename-tag", "c=d"]);
    assert_eq!(
        resolved.rename.into_iter().collect::<Vec<_>>(),
        [("a".into(), "b".into()), ("c".into(), "d".into())]
    );
}

#[test]
fn tags_are_dropped_renamed_and_added_whatever_their_case() {
    let mapping = mapping(
        "drop_tags = [\"OLD\"]\nrename_tags = { js = \"javascript\", a = \"b\", b = \"a\" }\n\
         add_tags = [\"imported\"]\ntoread_tag = \"later\"",
    );
    let tags = |read_later: bool| {
        let bookmark = Bookmark {
            tags: tag_list(&["old", "JS", "a", "b", "c"]),
            read_later,
            ..stored_at("https://a.test/")
        };
        mapping.apply(bookmark).0.tags.to_vec()
    };
    let renamed = ["javascript", "b", "a", "c"];
    assert_eq!(
        tags(false),
        strings(&[&renamed[..], &["imported"]].concat())
    );
    assert_eq!(
        tags(true),
        strings(&[&renamed[..], &["later", "imported"]].concat())
    );
}

/// By the tags the bookmark ends up with, and `always` is no exception.
#[test]
fn a_private_tag_keeps_a_bookmark_from_being_shared_whatever_the_mapping() {
    use Sharedness::{Exposed, HeldBack};
    for (toml, public, wanted) in [
        ("", true, (false, Some(HeldBack))),
        ("", false, (false, None)),
        ("public = \"always\"", false, (false, Some(HeldBack))),
        ("public = \"never\"", true, (false, None)),
        ("drop_tags = [\".x\"]", true, (true, None)),
        ("drop_tags = [\".x\"]", false, (false, None)),
        (
            "drop_tags = [\".x\"]\npublic = \"always\"",
            true,
            (true, None),
        ),
        (
            "drop_tags = [\".x\"]\npublic = \"always\"",
            false,
            (true, Some(Exposed)),
        ),
        ("rename_tags = { \".x\" = \"x\" }", true, (true, None)),
        (
            "rename_tags = { \".x\" = \".y\" }",
            true,
            (false, Some(HeldBack)),
        ),
        (
            "drop_tags = [\".x\"]\nadd_tags = [\".y\"]",
            true,
            (false, Some(HeldBack)),
        ),
    ] {
        let bookmark = Bookmark {
            tags: tag_list(&[".x"]),
            public,
            ..stored_at("https://a.test/")
        };
        let (mapped, sharedness) = mapping(toml).apply(bookmark);
        assert_eq!((mapped.public, sharedness), wanted, "{toml} {public}");
    }
}

#[test]
fn what_contradicts_itself_or_cannot_be_stored_is_refused() {
    let of_length = |length| format!("add_tags = [\"{}\"]", "t".repeat(length));
    mapping(&of_length(64));
    let long = of_length(65);
    for (toml, wanted) in [
        (long.as_str(), "over linkding's 64 characters"),
        ("add_tags = [\"a b\"]", "must not contain whitespace"),
        ("toread_tag = \"a,b\"", "must not contain a comma"),
        ("rename_tags = { a = \"\" }", "must not have an empty name"),
        (
            "drop_tags = [\"a\"]\nrename_tags = { A = \"b\" }",
            "in both `drop_tags` and `rename_tags`",
        ),
        (
            "drop_tags = [\"b\"]\nrename_tags = { a = \"B\" }",
            "`rename_tags` gives bookmarks the tag `B`, which `drop_tags` removes",
        ),
        (
            "drop_tags = [\"b\"]\ntoread_tag = \"b\"",
            "`toread_tag` gives bookmarks the tag `b`",
        ),
        (
            "rename_tags = { a = \"b\", A = \"c\" }",
            "`rename_tags` has one tag twice, as case makes no difference",
        ),
    ] {
        let error = Mapping::new(&[&table(toml)], NoteField::Notes).unwrap_err();
        assert!(error.to_string().contains(wanted), "{toml}: {error}");
    }
    for half in ["a=", "=b"] {
        let given = flags(&["--rename-tag", half]).unwrap();
        let error = Mapping::new(&[&given], NoteField::Notes).unwrap_err();
        assert!(error.to_string().contains("empty name"), "{half}: {error}");
    }
    let emptied = flags(&["--rename-tag", ""]).unwrap().rename_tags;
    assert_eq!(emptied, Some(BTreeMap::new()));
    for wrong in [
        &["--rename-tag", "a"][..],
        &["--rename-tag", "a=b", "--rename-tag", "a=c"],
        &["--public", "yes"],
    ] {
        flags(wrong).unwrap_err();
    }
}

/// A secret can be pasted under any of them.
#[test]
fn a_name_that_is_no_tag_is_refused_without_being_quoted() {
    let long = "SECRET".repeat(11);
    let whitespace = "must not contain whitespace";
    let comma = "must not contain a comma";
    let too_long = "must not be over linkding's 64 characters";
    for (toml, wanted) in [
        (
            "drop_tags = [\"\", \"SECRET x\"]",
            ("`drop_tags[1]`", whitespace),
        ),
        (
            "add_tags = [\"\", \"a\", \"SECRET,x\"]",
            ("`add_tags[2]`", comma),
        ),
        (
            &format!("add_tags = [\"{long}\"]"),
            ("`add_tags[0]`", too_long),
        ),
        ("toread_tag = \"SECRET,x\"", ("`toread_tag`", comma)),
        (
            &format!("toread_tag = \"{long}\""),
            ("`toread_tag`", too_long),
        ),
        (
            "rename_tags = { \"SECRET x\" = \"a\" }",
            ("an old name in `rename_tags`", whitespace),
        ),
        (
            "rename_tags = { a = \"SECRET x\" }",
            ("a new name in `rename_tags`", whitespace),
        ),
        (
            &format!("rename_tags = {{ a = \"{long}\" }}"),
            ("a new name in `rename_tags`", too_long),
        ),
        (
            "drop_tags = [\"a\"]\nrename_tags = { a = \"SECRET x\" }",
            ("a new name in `rename_tags`", whitespace),
        ),
    ] {
        let error = Mapping::new(&[&table(toml)], NoteField::Notes).unwrap_err();
        assert_eq!(error.to_string(), format!("{} {}", wanted.0, wanted.1));
    }
    let given = flags(&["--add-tag", "a", "--add-tag", "SECRET x"]).unwrap();
    let error = Mapping::new(&[&given], NoteField::Notes).unwrap_err();
    assert_eq!(error.to_string(), format!("`add_tags[1]` {whitespace}"));
    let error = flags(&["--rename-tag", "SECRET x=a", "--rename-tag", "SECRET x=b"]).unwrap_err();
    assert_eq!(
        error.to_string(),
        "`--rename-tag` is given twice for one tag"
    );
}

/// linkding makes several tags of one with a comma, so each is mapped, and each can be private.
#[test]
fn a_tag_with_a_comma_is_mapped_as_the_tags_linkding_makes_of_it() {
    let mapped = |toml: &str, tag: &str| {
        let bookmark = Bookmark {
            tags: tag_list(&[tag]),
            public: true,
            ..stored_at("https://a.test/")
        };
        let (mapped, sharedness) = mapping(toml).apply(bookmark);
        (mapped.tags.to_vec(), mapped.public, sharedness)
    };
    assert_eq!(
        mapped("", "a,.b,"),
        (strings(&["a", ".b"]), false, Some(Sharedness::HeldBack))
    );
    assert_eq!(
        mapped("drop_tags = [\".b\"]\nrename_tags = { a = \"c\" }", "a,.b"),
        (strings(&["c"]), true, None)
    );
}
