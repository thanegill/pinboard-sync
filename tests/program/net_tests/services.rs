//! Every command, for every source, from the services to Pinboard and linkding and back.
//! At the highest log level, so that no secret is in any line there is.

use super::fake_linkding::{bookmark, FakeLinkding};
use super::fake_services::FakeServices;
use crate::support::{Finished, Scratch, SECRET};

struct SourceCase {
    name: &'static str,
    /// Its account in the config.
    config: &'static str,
    /// What its one saved item is bookmarked as.
    url: &'static str,
    /// The same item, bookmarked in a way `cleanup` changes.
    untidy_url: &'static str,
}

const SOURCES: [SourceCase; 3] = [
    SourceCase {
        name: "reddit",
        config: "[[reddit]]\nusername = \"someone\"\ncookie = \"reddit_session=MADEUPSECRET\"\n",
        url: "https://old.reddit.com/r/rust/comments/abc/post/",
        untidy_url: "https://www.reddit.com/r/rust/comments/abc/post/",
    },
    SourceCase {
        name: "github",
        config: "[[github]]\ntoken = \"MADEUPSECRET\"\n",
        url: "https://github.com/Owner/Repo",
        untidy_url: "http://www.github.com/Owner/Repo/",
    },
    SourceCase {
        name: "hackernews",
        config: "[[hackernews]]\nusername = \"someone\"\n",
        url: "https://article.example/",
        untidy_url: "https://news.ycombinator.com/item?id=42",
    },
];

const PINBOARD: &str = "[[pinboard]]\ntoken = \"user:MADEUPSECRET\"\nrate_limit_secs = 0\n";
const NOTHING: [&str; 0] = [];

/// The services, a linkding, and a folder whose config has them both and one source.
struct Setup {
    services: FakeServices,
    linkding: FakeLinkding,
    scratch: Scratch,
}

impl Setup {
    async fn new(source_config: &str) -> Self {
        let services = FakeServices::start();
        let linkding = FakeLinkding::holding([]).await;
        let scratch = Scratch::new();
        let config = format!("{PINBOARD}{}{source_config}", linkding.config(SECRET));
        scratch.write("config.toml", config);
        Self {
            services,
            linkding,
            scratch,
        }
    }

    fn hold_everywhere(&self, url: &str) {
        self.services.hold_on_pinboard(url, "");
        self.linkding.hold(bookmark(1, url));
    }

    fn run(&self, args: &str) -> Finished {
        self.run_with(args, &[])
    }

    fn run_with(&self, args: &str, variables: &[(&str, &str)]) -> Finished {
        let args = ["-vvv", "--config", "config.toml"]
            .into_iter()
            .chain(args.split_whitespace());
        let mut program = self
            .services
            .reached_by(self.scratch.program(args), &self.scratch);
        for (name, value) in variables {
            program = program.env(name, value);
        }
        program.run()
    }

    /// The writes each side was sent since the last call.
    fn writes(&self) -> Vec<String> {
        let requests = self.services.take_requests();
        let to_pinboard = requests
            .into_iter()
            .filter(|request| request.contains("/posts/") && !request.ends_with("/all"));
        to_pinboard.chain(self.linkding.take_writes()).collect()
    }
}

#[tokio::test]
async fn sync_writes_a_saved_item_once_to_each_destination() {
    for source in &SOURCES {
        let setup = Setup::new(source.config).await;
        let dry_run = setup.run("sync --all --dry-run").succeeded();
        assert_eq!(
            dry_run.stdout.matches(source.url).count(),
            2,
            "{dry_run:#?}"
        );
        assert_eq!(setup.writes(), NOTHING, "{}", source.name);

        setup.run("sync --all").succeeded();
        assert_eq!(setup.services.urls_on_pinboard(), [source.url]);
        assert_eq!(setup.linkding.urls(), [source.url]);
        let writes = ["api.pinboard.in/v1/posts/add", "POST /api/bookmarks/"];
        assert_eq!(setup.writes(), writes);

        setup.run("sync --all").succeeded();
        assert_eq!(setup.writes(), NOTHING, "{}", source.name);
    }
}

#[tokio::test]
async fn cleanup_moves_an_untidy_bookmark_once_on_each_destination() {
    for source in &SOURCES {
        let setup = Setup::new(source.config).await;
        setup.hold_everywhere(source.untidy_url);
        let cleanup = format!("cleanup {}", source.name);
        let dry_run = setup.run(&format!("{cleanup} --dry-run")).succeeded();
        assert!(dry_run.stdout.contains(source.url), "{dry_run:#?}");
        assert_eq!(setup.writes(), NOTHING, "{}", source.name);

        setup.run(&cleanup).succeeded();
        assert_eq!(setup.services.urls_on_pinboard(), [source.url]);
        assert_eq!(setup.linkding.urls(), [source.url]);
        let writes = [
            "api.pinboard.in/v1/posts/add",
            "api.pinboard.in/v1/posts/delete",
            "PATCH /api/bookmarks/1/",
        ];
        assert_eq!(setup.writes(), writes);

        setup.run(&cleanup).succeeded();
        assert_eq!(setup.writes(), NOTHING, "{}", source.name);
    }
}

#[tokio::test]
async fn backup_writes_every_service_and_a_dry_run_nothing() {
    let sources: String = SOURCES.iter().map(|source| source.config).collect();
    let setup = Setup::new(&sources).await;
    setup.services.hold_on_pinboard("https://a.example/", "tag");
    // Which adds the certificate, so that the comparison starts after it.
    setup
        .run("backup --all --out snapshot --dry-run")
        .succeeded();
    let files = setup.scratch.files();
    assert!(!files.contains("snapshot"), "{files:?}");

    setup.run("backup --all --out snapshot").succeeded();
    let written = setup.scratch.files();
    let written: Vec<_> = written.difference(&files).map(String::as_str).collect();
    assert_eq!(
        written,
        [
            "snapshot",
            "snapshot/manifest.json",
            "snapshot/normalized",
            "snapshot/normalized/github-default.json",
            "snapshot/normalized/hackernews-someone.json",
            "snapshot/normalized/linkding.json",
            "snapshot/normalized/pinboard.json",
            "snapshot/normalized/reddit-someone.json",
            "snapshot/raw",
            "snapshot/raw/github-default-gists.json",
            "snapshot/raw/github-default.json",
            "snapshot/raw/hackernews-someone-favorites-comments.html",
            "snapshot/raw/hackernews-someone-favorites.html",
            "snapshot/raw/hackernews-someone.json",
            "snapshot/raw/linkding-archived.json",
            "snapshot/raw/linkding.json",
            "snapshot/raw/pinboard.json",
            "snapshot/raw/reddit-someone.json",
        ]
    );
    assert_eq!(setup.writes(), NOTHING);
}

#[tokio::test]
async fn import_copies_pinboard_into_linkding_once() {
    let setup = Setup::new("").await;
    setup
        .services
        .hold_on_pinboard("https://a.example/", "one two");
    setup.services.hold_on_pinboard("https://b.example/", "");
    let import = "import --from pinboard --to linkding";
    let dry_run = setup.run(&format!("{import} --dry-run")).succeeded();
    assert!(
        dry_run.stdout.contains("https://b.example/"),
        "{dry_run:#?}"
    );
    assert_eq!(setup.writes(), NOTHING);

    setup.run(import).succeeded();
    assert_eq!(
        setup.linkding.urls(),
        ["https://a.example/", "https://b.example/"]
    );
    assert_eq!(
        setup.linkding.bookmarks()[0]["tag_names"],
        serde_json::json!(["one", "two"])
    );
    assert_eq!(setup.writes(), ["POST /api/bookmarks/"; 2]);

    setup.run(import).succeeded();
    assert_eq!(setup.writes(), NOTHING);
}

#[tokio::test]
async fn doctor_checks_every_service() {
    let sources: String = SOURCES.iter().map(|source| source.config).collect();
    let setup = Setup::new(&sources).await;
    let doctor = setup.run("doctor").succeeded();
    assert_eq!(
        doctor.stdout,
        "✓ pinboard — 0 bookmark(s)\n\
         ✓ linkding — 0 bookmark(s), 0 archived\n\
         ✓ reddit[someone] — 1 item(s)\n\
         ✓ github — 1 item(s)\n\
         ✓ hackernews[someone] — 1 item(s)\n\
         All checks passed.\n"
    );
}

/// `config` with secrets the services refuse, quoting them.
fn with_wrong_secrets(config: &str) -> String {
    config.replace(SECRET, &format!("wrong-{SECRET}"))
}

#[tokio::test]
async fn a_service_that_quotes_a_refused_secret_does_not_get_it_printed() {
    let sources: String = SOURCES.iter().map(|source| source.config).collect();
    let setup = Setup::new(&sources).await;
    let config = std::fs::read_to_string(setup.scratch.path("config.toml")).unwrap();
    setup
        .scratch
        .write("config.toml", with_wrong_secrets(&config));
    let doctor = setup.run("doctor");
    assert_eq!(doctor.code, Some(1), "{doctor:#?}");
    let verdicts: Vec<char> = doctor
        .stdout
        .chars()
        .filter(|c| "✓✗".contains(*c))
        .collect();
    // Hacker News takes no secret.
    assert_eq!(verdicts, ['✗', '✗', '✗', '✗', '✓'], "{doctor:#?}");
    let log = &doctor.stderr;
    for quoted in [
        "?auth_token=[redacted]&",
        "no user has Token [redacted]",
        "cookie: [redacted]",
        "authorization: Bearer [redacted]",
    ] {
        assert!(log.contains(quoted), "{quoted}: {log}");
    }
}

/// The NixOS module sets the hook in the environment alone. One refusal is one alert, however
/// many destinations meet it.
#[tokio::test]
async fn a_refused_cookie_runs_the_hook_the_environment_names() {
    let setup = Setup::new(&with_wrong_secrets(SOURCES[0].config)).await;
    setup.hold_everywhere(SOURCES[0].untidy_url);
    let hook = "echo \"$SAVED_BOOKMARK_SYNC_EVENT\" >> hook.log";
    let variables = [("SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE", hook)];
    for run in [
        "sync --all",
        "cleanup --all",
        "backup reddit --out snapshot",
    ] {
        let finished = setup.run_with(run, &variables);
        assert_eq!(finished.code, Some(1), "{run}: {finished:#?}");
        let log = std::fs::read_to_string(setup.scratch.path("hook.log")).unwrap();
        assert_eq!(log, "reauth_required\n", "{run}");
        std::fs::remove_file(setup.scratch.path("hook.log")).unwrap();
    }
}
