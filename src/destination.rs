//! The service a run syncs to, cleans up or backs up: a configured destination's client,
//! behind the `BookmarkStore` and `BackupSource` ports.

use anyhow::Result;
use url::Url;

use crate::backup::{BackupDump, BackupSource};
use crate::bookmark::{Bookmark, BookmarkStore, TooLongToSend, Update};
use crate::pinboard::PinboardClient;
use crate::source::SourceError;

/// A destination's client.
pub enum DestinationClient {
    Pinboard(PinboardClient),
}

impl DestinationClient {
    /// Every bookmark the destination holds.
    pub async fn all(&self) -> Result<Vec<Bookmark>> {
        match self {
            Self::Pinboard(c) => c.all().await,
        }
    }
}

impl BackupSource for DestinationClient {
    async fn dump(&self) -> Result<BackupDump, SourceError> {
        match self {
            Self::Pinboard(c) => c.dump().await,
        }
    }
}

impl BookmarkStore for DestinationClient {
    async fn add(&self, b: &Bookmark) -> Result<()> {
        match self {
            Self::Pinboard(c) => c.add(b).await,
        }
    }

    async fn update(&self, b: &Bookmark) -> Result<Update> {
        match self {
            Self::Pinboard(c) => c.update(b).await,
        }
    }

    async fn delete(&self, url: &Url) -> Result<()> {
        match self {
            Self::Pinboard(c) => c.delete(url).await,
        }
    }

    fn fit(&self, b: Bookmark) -> Bookmark {
        match self {
            Self::Pinboard(c) => c.fit(b),
        }
    }

    fn kept_of_cut<'n>(&self, note: &'n str) -> Option<&'n str> {
        match self {
            Self::Pinboard(c) => c.kept_of_cut(note),
        }
    }

    fn can_write(&self, b: &Bookmark) -> Result<(), TooLongToSend> {
        match self {
            Self::Pinboard(c) => c.can_write(b),
        }
    }
}

#[cfg(test)]
mod net_tests {
    use super::*;
    use crate::test_support::stored_at;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Every forward reaches the Pinboard client, whose own tests cover what each does.
    #[tokio::test]
    async fn pinboard_calls_reach_the_client() {
        let server = MockServer::start().await;
        let posts = r#"[{"href":"https://example.com/","description":"t","extended":"","time":"2024-01-01T00:00:00Z","shared":"yes","toread":"no","tags":""}]"#;
        for (endpoint, body, calls) in [
            ("/posts/all", posts, 2),
            ("/posts/add", r#"{"result_code":"done"}"#, 2),
            ("/posts/delete", r#"{"result_code":"done"}"#, 1),
        ] {
            Mock::given(method("GET"))
                .and(path(endpoint))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .expect(calls)
                .mount(&server)
                .await;
        }
        let destination = DestinationClient::Pinboard(
            PinboardClient::with_base_url("user:tok".into(), server.uri()).unwrap(),
        );
        let stored = stored_at("https://example.com/");

        assert_eq!(destination.all().await.unwrap().len(), 1);
        assert_eq!(destination.dump().await.unwrap().raw[0].body, posts);
        destination.add(&stored).await.unwrap();
        assert_eq!(destination.update(&stored).await.unwrap(), Update::Written);
        destination.delete(&stored.url).await.unwrap();

        let long = Bookmark {
            note: "a long note ".repeat(800),
            ..stored.clone()
        };
        let fitted = destination.fit(long.clone());
        assert!(fitted.note.len() < long.note.len());
        let kept = destination.kept_of_cut(&fitted.note).unwrap();
        assert!(!kept.is_empty() && long.note.starts_with(kept));
        let unsendable = stored_at(&format!("https://example.com/{}", "a".repeat(10_000)));
        assert!(destination.can_write(&unsendable).is_err());
        assert!(destination.add(&unsendable).await.is_err());
        assert_eq!(
            destination.update(&unsendable).await.unwrap(),
            Update::TooLong
        );
    }
}
