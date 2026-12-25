use super::*;
use crate::destination::Destination;

fn config(toml: &str) -> Config {
    let linkding = "[[pinboard]]\n[[linkding]]\nurl = \"https://links.example.com\"\n";
    Config::parse(&format!("{linkding}{toml}")).unwrap()
}

/// What an import with the `import` table `toml` warns of.
fn warnings(toml: &str, config: &Config) -> Vec<String> {
    let mapping = Mapping::new(&[&toml::from_str(toml).unwrap()], NoteField::Notes).unwrap();
    let destinations = Destination::all(config);
    let to = destinations.last().unwrap().tiers();
    mapping.warnings(config, &destinations[0].tiers(), &to)
}

#[test]
fn what_cleanup_would_undo_or_take_for_its_own_is_warned_of() {
    let config = config(
        "[[reddit]]\nname = \"me\"\n[[github]]\ntags = [\"github-star\", \"code\"]\n\
         use_post_date = true\n[[hackernews]]\n",
    );
    for (toml, wanted) in [
        ("note_field = \"notes\"", &[][..]),
        (
            "note_field = \"both\"",
            &["`cleanup` keeps only that copy of a note up to date"],
        ),
        (
            "note_field = \"description\"",
            &["`cleanup` will move there from `description`"],
        ),
        (
            "drop_tags = [\"reddit\", \"mine\"]",
            &["`cleanup reddit` may put `reddit` back, as reddit[me] writes it"],
        ),
        (
            "rename_tags = { \"lang:rust\" = \"rust\" }",
            &["`cleanup github` may put `lang:rust` back, as github writes it"],
        ),
        (
            "drop_tags = [\"GitHub-Star\"]",
            &["`cleanup github` no longer knows the stars and gists github saved"],
        ),
        (
            "add_tags = [\"github-star\"]",
            &["it may rewrite the title, tags and date of your own"],
        ),
        (
            "drop_tags = [\"github-gist\"]",
            &["`cleanup github` no longer knows the gists github saved"],
        ),
        (
            "add_tags = [\"lang:perl\"]",
            &["`cleanup github` may remove `lang:perl`, which `add_tags` gives bookmarks"],
        ),
        (
            "rename_tags = { \"Subreddit:Rust\" = \"rust\" }",
            &[
                "`cleanup reddit` may put `Subreddit:Rust` back",
                "`cleanup reddit` removes `rust` again",
            ],
        ),
        (
            "add_tags = [\"subreddit\"]",
            &["`cleanup reddit` may remove `subreddit`"],
        ),
        (
            "drop_tags = [\"code\"]",
            &["`cleanup github` may put `code` back, as github writes it"],
        ),
        (
            "drop_tags = [\"hackernews\"]",
            &["`cleanup hackernews` may put `hackernews` back, as hackernews writes it"],
        ),
        (
            "drop_tags = [\"find-hn\"]",
            &["`cleanup hackernews --link-discussions` doesn't find"],
        ),
        (
            "toread_tag = \"find-hn\"",
            &["`toread_tag` gives bookmarks `find-hn`, by which"],
        ),
        (
            "drop_tags = [\"author:hackernews:a\"]",
            &["`cleanup hackernews` may put `author:hackernews:a` back"],
        ),
        (
            "rename_tags = { \".x\" = \"x\" }",
            &["`.x` is private on Pinboard"],
        ),
        ("rename_tags = { \".x\" = \"x\" }\npublic = \"never\"", &[]),
        ("rename_tags = { Reddit = \"REDDIT\" }", &[]),
        ("rename_tags = { GitHub-Star = \"github-star\" }", &[]),
        (
            "rename_tags = { github-star = \"GitHub-Star\" }",
            &["spelled `GitHub-Star`, not `github-star`, `cleanup github` may no longer know"],
        ),
        (
            "date = \"now\"",
            &["`cleanup` may date back what github saved"],
        ),
    ] {
        let warnings = warnings(toml, &config);
        assert_eq!(warnings.len(), wanted.len(), "{toml}: {warnings:?}");
        for (warning, wanted) in warnings.iter().zip(wanted) {
            assert!(warning.contains(wanted), "{toml}: {warning}");
        }
    }
}

/// With the same settings on both, a `cleanup` before the import has done it on Pinboard.
#[test]
fn kept_dates_are_warned_of_where_cleanup_dates_unlike_on_pinboard() {
    let warned = |linkding: &str, reddit: &str| {
        let config = Config::parse(&format!(
            "[[pinboard]]\n[[linkding]]\nurl = \"https://links.example.com\"\n{linkding}\n\
             [[reddit]]\n{reddit}\n[[github]]\n"
        ));
        warnings("", &config.unwrap())
    };
    let nothing = Vec::<String>::new();
    assert_eq!(warned("", "use_post_date = true"), nothing);
    assert_eq!(warned("", "cleanup_stale_to_now = true"), nothing);
    assert_eq!(warned("cleanup_stale_to_now = true", ""), nothing);
    for linkding in ["cleanup_stale_to_now = true", "post_date_max_age_days = 9"] {
        let warnings = warned(linkding, "use_post_date = true");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let wanted = "`cleanup` may change the dates of what reddit saved, as";
        assert!(warnings[0].starts_with(wanted), "{warnings:?}");
    }
}

#[test]
fn an_account_without_gists_has_no_warning_of_them() {
    let config = config("[[github]]\ngists = false\ngist_tags = [\"github-star\", \"gist\"]\n");
    let nothing = Vec::<String>::new();
    assert_eq!(warnings("drop_tags = [\"gist\"]", &config), nothing);
    let of_stars = warnings("drop_tags = [\"github-star\"]", &config);
    assert_eq!(of_stars.len(), 1);
    assert!(of_stars[0].contains("knows the stars github saved"));
}

#[test]
fn the_standard_mapping_has_nothing_to_warn_of() {
    let config = config("[[reddit]]\nuse_post_date = true\n[[github]]\n[[hackernews]]\n");
    assert_eq!(warnings("", &config), Vec::<String>::new());
}
