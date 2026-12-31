//! A tag a source makes that is over linkding's limit, which `sync` stores cut.

use serde_json::json;

use super::*;
use crate::linkding::fake::{Fake, held, with};
use crate::sync::write_drafts;
use crate::tags::Tags;
use crate::test_support::{capturing_logs, listing_entry, tag_list, warnings};

const POST: &str = "https://old.reddit.com/r/rust/comments/ghi/x/";

/// What one `cleanup reddit` of the bookmarks in `fake` warns of.
async fn clean(fake: &Fake, reddit: &MockServer) -> Vec<String> {
    let client = fake.client();
    let run = async {
        let view = AccountView::new(client.all().await.unwrap());
        let store = CleanupStore::new(&client, view, WriteMode::Live, OnDuplicate::Merge);
        naming_source("test", reddit_pass(reddit).run(&store)).await
    };
    let run = Box::pin(naming_destination("linkding", run));
    let (result, logs) = capturing_logs(run).await;
    result.unwrap();
    warnings(&logs).into_iter().map(str::to_owned).collect()
}

#[tokio::test]
async fn cleanup_agrees_with_sync_on_a_flair_tag_linkding_has_no_room_for() {
    let post = json!({
        "name": "t3_ghi", "title": "The post", "selftext": "", "is_self": true,
        "subreddit": "rust", "author": "ann", "permalink": "/r/rust/comments/ghi/x/",
        "link_flair_text": "é".repeat(80),
    });
    let reddit = MockServer::start().await;
    let info = json!({ "data": { "children": [{ "kind": "t3", "data": post }] } });
    Mock::given(path("/api/info.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(info))
        .mount(&reddit)
        .await;
    let draft = listing_entry("t3", post)
        .into_saved_item("old.reddit.com")
        .and_then(|item| item.into_draft(&RedditConfig::default()))
        .unwrap();
    let flair = |length: usize| format!("reddit-flair:{}", "é".repeat(length));
    let warning = format!(
        "tag `{}` of {POST} cut to linkding's 64 characters: `{}`",
        flair(80),
        flair(51)
    );
    let cut = ["author:reddit:ann", "reddit", &flair(51), "subreddit:rust"];

    let synced = Fake::holding(Vec::new()).await;
    let client = synced.client();
    let sync = write_drafts(&client, std::slice::from_ref(&draft), WriteMode::Live);
    let run = Box::pin(naming_destination("linkding", sync));
    let (tally, logs) = capturing_logs(run).await;
    assert_eq!((tally.written, tally.failed), (1, 0));
    assert_eq!(warnings(&logs), [format!("WARN linkding: {warning}")]);
    assert_eq!(clean(&synced, &reddit).await, [""; 0]);
    assert_eq!(synced.changes(), [format!("POST {POST}")]);

    let untagged = json!({ "notes": "", "tag_names": ["reddit"], "title": "The post" });
    let backfilled = Fake::holding(vec![with(held(1, POST), &untagged)]).await;
    let said = clean(&backfilled, &reddit).await;
    assert_eq!(said, [format!("WARN linkding: test: {warning}")]);
    assert_eq!(clean(&backfilled, &reddit).await, [""; 0]);
    assert_eq!(backfilled.changes().len(), 1);

    for fake in [synced, backfilled] {
        let stored: Vec<String> =
            serde_json::from_value(fake.bookmark(1)["tag_names"].clone()).unwrap();
        assert!(
            !Tags::from(stored.clone()).differs_from(&tag_list(&cut)),
            "{stored:?}"
        );
    }

    let pinboard = destination_at(&reddit, &[]).client;
    let (kept, logs) = capturing_logs(async {
        pinboard.warn_cut_tags(&draft.bookmark);
        pinboard.fit_new(draft.bookmark.clone())
    })
    .await;
    assert_eq!(kept.tags, draft.bookmark.tags);
    assert_eq!(warnings(&logs), [""; 0]);
}
