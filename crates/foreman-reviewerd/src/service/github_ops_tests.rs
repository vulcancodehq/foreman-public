use super::*;
use crate::store::{FindingCategory, FindingSeverity};
use foreman_github::GitHubClient;
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn only_a_definite_refusal_means_that_nothing_was_posted() {
    let api = |status| GitHubError::Api {
        status,
        message: String::new(),
        body: None,
    };
    let cut = || GitHubError::Json(serde_json::from_str::<Value>("{").unwrap_err());
    let shared = |err| GitHubError::Shared(Arc::new(err));
    let make_transport = || async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move {
            let _ = listener.accept().await;
        });
        let client = GitHubClient::builder()
            .api_base_url(format!("http://{addr}"))
            .build()
            .unwrap();
        let tok = SecretString::from("t".to_owned());
        let err = client
            .get::<Value>(&tok, "/x", RequestOptions::default())
            .await
            .unwrap_err();
        accept.await.unwrap();
        assert!(matches!(err, GitHubError::Transport(_)));
        err
    };
    let (transport, shared_transport) = (make_transport().await, shared(make_transport().await));
    for (error, refused) in [
        (api(400), true),
        (api(403), true),
        (api(422), true),
        (api(408), false),
        (api(499), false),
        (api(201), false),
        (api(502), false),
        (GitHubError::Unauthorized { message: "".into() }, true),
        (GitHubError::NotFound { message: "".into() }, true),
        (GitHubError::InvalidUrl("bad".into()), true),
        (GitHubError::InvalidConfig("bad".into()), true),
        (
            GitHubError::RateLimited {
                bucket: foreman_github::RateLimitBucket::Core,
                priority: foreman_github::Priority::Normal,
                retry_at: chrono::DateTime::UNIX_EPOCH,
                reason: foreman_github::RateLimitReason::PrimaryExhausted,
            },
            true,
        ),
        (
            GitHubError::SecondaryRateLimited {
                bucket: foreman_github::RateLimitBucket::Core,
                retry_after: Duration::from_secs(60),
                retry_at: chrono::DateTime::UNIX_EPOCH,
            },
            true,
        ),
        (GitHubError::Jwt("bad".into()), true),
        (GitHubError::GraphQl { errors: vec![] }, false),
        (GitHubError::InvalidTokenResponse("bad".into()), false),
        (cut(), false),
        (transport, false),
        (shared_transport, false),
        (shared(api(502)), false),
        (shared(shared(api(503))), false),
        (shared(cut()), false),
        (shared(api(422)), true),
        (shared(api(403)), true),
        (GitHubError::GraphQlEmptyData, false),
    ] {
        assert_eq!(was_refused(&error), refused, "{error}");
    }
}

#[test]
fn review_body_fits_github_and_drops_findings_last() {
    let finding = |severity, n: usize, title: usize, body: usize| ReviewFinding {
        id: format!("F{n}"),
        severity,
        category: FindingCategory::Divergence,
        path: Some("a` @team `.rs".to_owned()),
        line: Some(9),
        title: "`".to_owned() + &"t".repeat(title),
        body: "\u{1F6A8}".repeat(body),
        previous: None,
    };
    for (name, summary, count, title, body, all_listed, advisories, all_advised) in [
        ("everything fits", 33_000, 100, 20, 10, true, 3, true),
        ("long text", 80_000, 100, 295, 20_000, true, 100, false),
        ("long titles", 80_000, 100, 70_000, 1, true, 100, false),
        (
            "too many findings",
            33_000,
            17_000,
            1,
            1,
            false,
            17_000,
            false,
        ),
    ] {
        let findings: Vec<_> = (0..count)
            .map(|n| finding(FindingSeverity::High, n, title, body))
            .chain((0..advisories).map(|n| finding(FindingSeverity::Low, n, title, body)))
            .collect();
        let commentable = HashMap::from([("b.rs".to_owned(), HashSet::from([9]))]);
        let placed = place_findings(&findings, &commentable);
        assert!(placed.comments.is_empty(), "{name}");
        let summary = "s".repeat(summary);
        let text = review_body(
            "heading",
            &summary,
            &placed.unplaced,
            &placed.advisories,
            "footer",
        );
        assert!(text.len() <= MAX_GITHUB_TEXT_BYTES, "{name}");
        assert!(text.ends_with("\n\nfooter"), "{name}");
        let (text, advised) = text
            .split_once("\n\n### Advisories (non-blocking)")
            .unwrap();
        assert!(advised.len() <= 8_100, "{name}");
        let shown = advised.matches("\n\n- **low** (`").count();
        assert!(shown > 0, "{name}");
        assert_eq!(shown == advisories, all_advised, "{name}");
        let dropped = format!("{} more advisories did not fit.", advisories - shown);
        assert_eq!(advised.contains(&dropped), !all_advised, "{name}");
        let listed = text.matches("\n\n- **").count();
        assert_eq!(
            text.matches("- **high** (`a? @team ?.rs:9`): Divergence from filed intent: `t")
                .count(),
            listed,
            "{name}"
        );
        assert_eq!(listed == count, all_listed, "{name}");
        let dropped = format!("{} more findings did not fit.", count - listed);
        assert_eq!(text.contains(&dropped), !all_listed, "{name}");
    }
}
