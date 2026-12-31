//! What each source's cleanup makes of its own tags in another case, which are the same tags
//! on linkding and others on Pinboard.

use serde_json::json;

use super::notes::{COMMENT, GIST, POST, REPO, Thread, pass_for, sources};
use super::*;
use crate::linkding::fake::{Fake, held, with};
use crate::test_support::tag_list;

const ARTICLE: &str = "https://example.com/x";

/// A bookmark's URL and tags, and its tags after a cleanup on linkding and on Pinboard.
type Case = (
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
    &'static [&'static str],
);

const CASES: [Case; 9] = [
    (
        REPO,
        &["GitHub-Star", "Lang:Go", "Author:GitHub:old", "mine"],
        &["GitHub-Star", "mine", "AUTHOR:GitHub:o"],
        &["GitHub-Star", "Lang:Go", "Author:GitHub:old", "mine"],
    ),
    (
        REPO,
        &["github-star", "Lang:Go"],
        &["github-star", "AUTHOR:GitHub:o"],
        &["github-star", "Lang:Go", "author:github:o"],
    ),
    (
        REPO,
        &["GitHub", "Lang:Go"],
        &["GitHub", "Lang:Go"],
        &["GitHub", "Lang:Go"],
    ),
    (
        GIST,
        &["GitHub-Star", "GitHub-Gist", "Lang:Go"],
        &["GitHub-Star", "GitHub-Gist", "AUTHOR:GitHub:o"],
        &["GitHub-Star", "GitHub-Gist", "Lang:Go"],
    ),
    (
        GIST,
        &["GitHub-Star", "Lang:Go"],
        &["GitHub-Star", "Lang:Go"],
        &["GitHub-Star", "Lang:Go"],
    ),
    (
        POST,
        &["Reddit", "Subreddit:rust", "Author:Reddit:me"],
        &["Reddit", "Subreddit:rust", "Author:Reddit:me"],
        &[
            "Author:Reddit:me",
            "Reddit",
            "Subreddit:rust",
            "author:reddit:ann",
            "reddit",
            "subreddit:rust",
        ],
    ),
    (
        COMMENT,
        &["Reddit", "Reddit-Comment", "Subreddit:rust"],
        &[
            "Reddit",
            "Reddit-Comment",
            "Subreddit:rust",
            "author:reddit:ann",
        ],
        &[
            "Reddit",
            "Reddit-Comment",
            "Subreddit:rust",
            "author:reddit:ann",
            "reddit",
            "reddit-comment",
            "subreddit:rust",
        ],
    ),
    (
        ARTICLE,
        &["To-Link", "mine"],
        &["mine", "HackerNews"],
        &["To-Link", "mine"],
    ),
    (
        ARTICLE,
        &["to-link", "To-Link"],
        &["HackerNews"],
        &["To-Link", "hackernews"],
    ),
];

fn sorted(tags: impl IntoIterator<Item = impl Into<String>>) -> Vec<String> {
    let mut tags: Vec<String> = tags.into_iter().map(Into::into).collect();
    tags.sort();
    tags
}

/// One cleanup of what `fake` holds.
async fn run_on(fake: &Fake, pass: &CleanupPass) {
    let client = fake.client();
    let run = async {
        let view = AccountView::new(client.all().await.unwrap());
        let store = CleanupStore::new(&client, view, WriteMode::Live, OnDuplicate::Merge);
        naming_source("test", pass.run(&store)).await
    };
    Box::pin(naming_destination("linkding", run)).await.unwrap();
}

#[tokio::test]
async fn linkding_tags_are_known_whatever_their_case_and_keep_their_spelling() {
    let sources = sources("said", Thread::Given, true).await;
    for (url, tags, wanted, _) in CASES {
        let case = format!("{url} {tags:?}");
        let spelled = json!({ "tag_names": ["AUTHOR:GitHub:o", "HackerNews"] });
        let fake = Fake::holding(vec![
            with(held(1, url), &json!({ "tag_names": tags, "notes": "" })),
            with(held(2, "https://example.com/other"), &spelled),
        ])
        .await;
        let pass = pass_for(url, &sources);
        run_on(&fake, &pass).await;
        let stored = fake.bookmark(1);
        let names = stored["tag_names"].as_array().unwrap();
        let names = names.iter().map(|name| name.as_str().unwrap());
        assert_eq!(sorted(names), sorted(wanted.to_vec()), "{case}");
        let changes = fake.changes();
        assert!(changes.len() <= 1, "{case}: {changes:?}");
        run_on(&fake, &pass).await;
        assert_eq!(fake.changes(), changes, "a second run of {case}");
    }
}

#[tokio::test]
async fn pinboard_tags_are_known_only_as_configured() {
    let sources = sources("said", Thread::Given, true).await;
    for (url, tags, _, wanted) in CASES {
        let case = format!("{url} {tags:?}");
        let pinboard = accepting_pinboard().await;
        let stored = Bookmark {
            tags: tag_list(tags),
            ..stored_at(url)
        };
        let open = destination_at(&pinboard, &[stored]);
        let run = async {
            let view = AccountView::new(open.bookmarks.clone());
            let store = CleanupStore::new(&open.client, view, WriteMode::Live, OnDuplicate::Merge);
            naming_source("test", pass_for(url, &sources).run(&store)).await
        };
        let run = Box::pin(naming_destination("pinboard", run));
        crate::http::recording_waits(run).await.0.unwrap();
        let requests = pinboard.received_requests().await.unwrap();
        let sent = requests.iter().filter_map(|request| {
            let mut pairs = request.url.query_pairs();
            pairs.find(|(key, _)| key == "tags")
        });
        let sent: Vec<String> = sent.map(|(_, tags)| tags.into_owned()).collect();
        let after = sent.last().map_or(sorted(tags.to_vec()), |tags| {
            sorted(tags.split_whitespace())
        });
        assert_eq!(after, sorted(wanted.to_vec()), "{case}: {sent:?}");
    }
}

/// Each keeps up its own tags beside the other's, whichever of them runs.
#[tokio::test]
async fn two_accounts_whose_tags_differ_in_case_undo_nothing_of_each_other() {
    let sources = sources("said", Thread::Given, true).await;
    let account = |tags: [&str; 2], author_prefix: &str| {
        let mut config = GitHubConfig {
            tags: vec![tags[0].into()],
            author_prefix: author_prefix.into(),
            ..GitHubConfig::default()
        };
        config.gists.tags = tags.map(Into::into).to_vec();
        config.gists.author_prefix = author_prefix.into();
        config
    };
    let accounts = [
        account(["GitHub-Star", "GitHub-Gist"], "by:"),
        account(["github-star", "github-gist"], "By:Work:"),
    ];
    let tags = json!({ "tag_names": ["github-star", "github-gist"] });
    let fake = Fake::holding(vec![with(held(1, REPO), &tags), with(held(2, GIST), &tags)]).await;
    let run_as = async |account: &GitHubConfig| {
        let pass = CleanupPass::GitHub(GitHubCleanup {
            client: GitHubClient::with_base_url("t".into(), account.clone(), sources.uri()),
            configured: accounts.to_vec(),
            dates: NO_DATING,
        });
        run_on(&fake, &pass).await;
        fake.changes().len()
    };
    run_as(&accounts[0]).await;
    let first_round = run_as(&accounts[1]).await;
    for id in [1, 2] {
        let names = fake.bookmark(id)["tag_names"].clone();
        let names = names.as_array().unwrap().iter();
        let names = sorted(names.map(|name| name.as_str().unwrap()));
        assert_eq!(names, ["By:Work:o", "by:o", "github-gist", "github-star"]);
    }
    for account in accounts.iter().chain(&accounts) {
        assert_eq!(run_as(account).await, first_round, "{:?}", fake.changes());
    }
}
