//! What the listener's other devices are told of the accounts here.

use account::connect::Login;

use super::*;

/// An account on a server of the listener's own, which acts as one of its profiles.
struct Server {
    offline: Arc<AtomicBool>,
}

#[async_trait]
impl MusicProvider for Server {
    fn name(&self) -> &'static str {
        "Jellyfin"
    }
    fn slug(&self) -> &'static str {
        "jellyfin-2"
    }
    fn kind(&self) -> &'static str {
        "jellyfin"
    }
    fn location(&self) -> Option<String> {
        Some("https://music.example.com/".into())
    }
    fn identities(&self) -> Vec<music::Identity> {
        ["kids", "ada"]
            .map(|id| music::Identity {
                account: music::AccountChoice {
                    id: id.into(),
                    name: id.into(),
                    detail: None,
                },
                active: id == "ada",
            })
            .into()
    }
    fn sign_in_options(&self) -> Vec<SignIn> {
        Vec::new()
    }
    fn stored(&self) -> bool {
        true
    }
    async fn restore(&self) -> Result<Option<ProviderSession>> {
        if self.offline.load(Ordering::Relaxed) {
            anyhow::bail!("error sending request");
        }
        let session = Scripted::default().session();
        Ok(Some(ProviderSession {
            profile: music::UserProfile {
                page: Some("https://music.example.com/ada".into()),
                ..session.profile
            },
            ..session
        }))
    }
    async fn sign_in(
        &self,
        _: SignIn,
        _: music::PromptSink,
        _: music::InputSource,
    ) -> Result<ProviderSession> {
        unreachable!()
    }
    fn sign_out(&self) {}
}

fn folder(slug: &str) -> PathBuf {
    music::credentials::dir(&format!("test-login-{}-{slug}", std::process::id()))
}

fn launch(offline: bool) -> Accounts {
    let offline = Arc::new(AtomicBool::new(offline));
    Accounts::with(
        vec![
            Scripted::new([Reply::Session]),
            Arc::new(Server { offline }),
        ],
        Settings::for_test(),
        Arc::new(youtube::YouTubeLyrics::new()),
        Some(folder),
    )
}

#[tokio::test]
async fn the_accounts_are_told_of_as_the_desktop_tells_of_them() {
    // the page of an account tells it apart where there is one, then the profile and the server
    let server = Login::new(
        "jellyfin",
        "https://music.example.com/ada",
        Some("ada"),
        Some("music.example.com"),
    );
    let scripted = Login::new("scripted", "ada", None, None);
    let accounts = launch(false);
    assert_eq!(accounts.logins(), [], "nobody is signed in yet");
    accounts.restore("scripted").await.unwrap();
    accounts.restore("jellyfin-2").await.unwrap();
    let logins = [
        ("scripted".to_owned(), scripted.clone()),
        ("jellyfin-2".to_owned(), server.clone()),
    ];
    assert_eq!(accounts.logins(), logins);
    assert_eq!(
        accounts.slot_for(Some(&server), "").as_deref(),
        Some("jellyfin-2")
    );
    assert_eq!(
        accounts.slot_for(None, "jellyfin").as_deref(),
        Some("jellyfin-2")
    );
    let other = Login::new("jellyfin", "somebody", None, None);
    assert_eq!(accounts.slot_for(Some(&other), "jellyfin"), None);

    // one that is out of reach is still the same account
    let accounts = launch(true);
    let kept = accounts.restore("jellyfin-2").await.unwrap().unwrap();
    assert!(kept.away);
    assert_eq!(accounts.login("jellyfin-2"), Some(server));
    accounts.sign_out("jellyfin-2");
    assert_eq!(accounts.login("jellyfin-2"), None);
    for slug in ["scripted", "jellyfin-2"] {
        std::fs::remove_dir_all(folder(slug)).ok();
    }
}
