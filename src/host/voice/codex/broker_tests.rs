use serde_json::json;
use tokio::io::{duplex, sink, split};

use super::*;

fn active_account() -> Value {
    json!({
        "account": {
            "type": "chatgpt", "planType": "plus", "email": "Fixture@example.invalid",
            "workspaceName": "fixture workspace"
        },
        "requiresOpenaiAuth": true,
        "userId": "fixture-user",
        "workspaceRouting": {
            "backendOrigin": "HTTPS://chatgpt.com/",
            "chatgptAccountId": "fixture-account",
            "accountRoutingOverride": "NO_CONSTRAINT"
        }
    })
}

fn claims() -> Value {
    json!({
        "exp": 4_102_444_800_u64,
        "https://api.openai.com/auth": {
            "chatgpt_account_id": "fixture-account", "chatgpt_user_id": "fixture-user"
        },
        "https://api.openai.com/profile": {"email": "fixture@EXAMPLE.INVALID"}
    })
}

fn status(claims: &Value) -> Value {
    let payload = crate::sys::base64::encode(claims.to_string().as_bytes());
    let payload = payload
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_");
    json!({"requiresOpenaiAuth": true, "authMethod": "chatgpt", "authToken": format!("a.{payload}.b")})
}

async fn exchange(
    active: &Value,
    status: &Value,
    confirmed: &Value,
) -> (Result<Login, &'static str>, Vec<Value>) {
    let (hub, broker) = duplex(4096);
    let (output, input) = split(hub);
    let (from_hub, mut to_hub) = split(broker);
    let mut requests = BufReader::new(from_hub).lines();
    let conversation = async {
        let mut seen = Vec::new();
        let replies = [
            Some("{\"method\":\"account/updated\",\"params\":{}}\n{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n".to_owned()),
            None,
            Some(format!("{}\n", json!({"id": 2, "result": active}))),
            Some(format!("{}\n", json!({"id": 3, "result": status}))),
            Some(format!("{}\n", json!({"id": 4, "result": confirmed}))),
        ];
        while let Some(request) = requests.next_line().await.unwrap() {
            if let Some(reply) = replies.get(seen.len()).expect("unexpected broker request") {
                to_hub.write_all(reply.as_bytes()).await.unwrap();
            }
            seen.push(serde_json::from_str(&request).unwrap());
        }
        seen
    };
    timeout(Duration::from_secs(2), async {
        tokio::join!(read_account(input, output), conversation)
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn confirms_managed_account_without_refreshing_or_starting_a_turn() {
    let active = active_account();
    let status = status(&claims());
    let (result, requests) = exchange(&active, &status, &active).await;
    let login = result.unwrap();
    assert_eq!(login.account, "fixture-account");
    assert_eq!(Some(login.token.as_str()), status["authToken"].as_str());
    assert_eq!(
        requests,
        [
            json!({"id": 1, "method": "initialize", "params": {"clientInfo": {
                "name": "cataly-voice", "version": env!("CARGO_PKG_VERSION")
            }}}),
            json!({"method": "initialized"}),
            json!({"id": 2, "method": "account/read", "params": {"refreshToken": false}}),
            json!({"id": 3, "method": "getAuthStatus", "params": {"includeToken": true, "refreshToken": false}}),
            json!({"id": 4, "method": "account/read", "params": {"refreshToken": false}}),
        ]
    );
}

#[tokio::test]
async fn rejects_ineligible_or_routed_accounts_before_requesting_a_token() {
    let status = status(&claims());
    for (pointer, value) in [
        ("/account/type", json!("apiKey")),
        ("/account/planType", json!("free")),
        (
            "/account/planType",
            json!("self_serve_business_usage_based"),
        ),
        ("/account/planType", json!("enterprise_cbp_usage_based")),
        ("/account/planType", json!("unknown")),
        ("/requiresOpenaiAuth", json!(false)),
        (
            "/workspaceRouting",
            json!(["https://chatgpt.com", null, "fixture-account"]),
        ),
        ("/workspaceRouting/accountRoutingOverride", json!("us")),
        (
            "/workspaceRouting/backendOrigin",
            json!("https://chatgpt.com@different.invalid"),
        ),
    ] {
        let mut active = active_account();
        *active.pointer_mut(pointer).unwrap() = value;
        let (result, requests) = exchange(&active, &status, &active).await;
        assert!(result.is_err(), "accepted {pointer}");
        assert_eq!(requests.last().unwrap()["method"], "account/read");
    }
}

#[tokio::test]
async fn rejects_account_switches_and_mismatched_or_api_key_credentials() {
    let active = active_account();
    let mut changed = active.clone();
    changed["account"]["workspaceName"] = json!("another fixture workspace");
    let (result, _) = exchange(&active, &status(&claims()), &changed).await;
    assert_eq!(
        result.err(),
        Some("The active Codex account changed during voice startup")
    );

    let mut expired = claims();
    expired["exp"] = json!(0);
    let mut wrong_account = claims();
    wrong_account["https://api.openai.com/auth"]["chatgpt_account_id"] = json!("other-account");
    for claims in [expired, wrong_account] {
        let (result, _) = exchange(&active, &status(&claims), &active).await;
        assert_eq!(
            result.err(),
            Some("The Codex managed login is expired or does not match the active account")
        );
    }

    let key = json!({"requiresOpenaiAuth": true, "authMethod": "apiKey", "authToken": "private-fixture-marker"});
    let (result, requests) = exchange(&active, &key, &active).await;
    assert_eq!(result.err(), Some(UNEXPECTED));
    assert_eq!(requests.last().unwrap()["method"], "getAuthStatus");
}

#[tokio::test]
async fn rejects_unbounded_frames_and_uncorrelated_responses() {
    for wire in [
        format!("{}\n", " ".repeat(FRAME_CAP + 1)),
        "{\"id\":4,\"result\":{}}\n".into(),
        "{\"id\":1,\"method\":\"account/login/start\",\"params\":{}}\n".into(),
        "{\"id\":1,\"result\":[]}\n".into(),
    ] {
        assert_eq!(
            read_account(sink(), wire.as_bytes()).await.err(),
            Some(UNEXPECTED)
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn dropping_the_broker_stops_the_cli_wrapper_and_its_inherited_output() {
    use crate::sys::fs::tests::{make_executable, scratch};

    let home = scratch("codex-broker");
    let bin = home.join(".local/bin");
    fs::create_dir_all(&bin).unwrap();
    let script = bin.join("codex");
    fs::write(
        &script,
        "#!/bin/sh\n/bin/sleep 8 &\nprintf 'ready\\n'\nwait\n",
    )
    .unwrap();
    // The fixture helper appends `.executable` to avoid a directly written executable inode.
    make_executable(&script);
    let cwd = PrivateCwd::create().unwrap();
    let child = broker_command(|key| match key {
        "HOME" => Some(home.as_os_str().to_owned()),
        "PATH" => Some("/untrusted-fixture-path".into()),
        _ => None,
    })
    .unwrap()
    .current_dir(&cwd.0)
    .spawn()
    .unwrap();
    let mut broker = Broker(child);
    let mut output = BufReader::new(broker.0.stdout.take().unwrap());
    let mut ready = String::new();
    timeout(Duration::from_secs(2), output.read_line(&mut ready))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ready, "ready\n");
    drop(broker);
    assert_eq!(
        timeout(Duration::from_secs(2), output.read_line(&mut String::new()))
            .await
            .expect("the wrapped child still held stdout")
            .unwrap(),
        0
    );
    let dir = cwd.0.clone();
    drop(cwd);
    assert!(!dir.exists());
}
