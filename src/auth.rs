use std::{
    env,
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
};

use anyhow::{Context, Result};

const REDIRECT_PORT: u16 = 3000;
const REDIRECT_URI: &str = "http://localhost:3000";

// The token lands in the URL fragment (#access_token=...) which the server
// never sees. This page's JS reads it and does a second GET /token?value=...
const CALLBACK_HTML: &str = r#"<!DOCTYPE html>
<html>
<head><title>Twitch Auth</title></head>
<body>
<p>Authenticating, please wait...</p>
<script>
  const params = new URLSearchParams(window.location.hash.slice(1));
  const token = params.get('access_token');
  if (token) {
    fetch('/token?value=' + token).then(() => {
      document.body.innerHTML = '<h2>Done! You can close this tab and return to the terminal.</h2>';
    });
  } else {
    document.body.innerHTML = '<h2>Error: no token found in URL.</h2>';
  }
</script>
</body>
</html>"#;

pub fn auth_url(client_id: &str) -> String {
    format!(
        "https://id.twitch.tv/oauth2/authorize\
         ?client_id={}\
         &redirect_uri={}\
         &response_type=token\
         &scope=chat%3Aread+chat%3Aedit",
        client_id, REDIRECT_URI
    )
}

/// Full OAuth flow: open browser → capture token → fetch username → save to .env.
pub async fn run_oauth_flow(client_id: &str) -> Result<(String, String)> {
    let url = auth_url(client_id);

    println!("\n=== Twitch Authentication ===");
    println!("Opening your browser for authorization...");
    println!("If it does not open automatically, visit:\n  {}\n", url);

    let _ = open::that(&url);

    let token = tokio::task::spawn_blocking(capture_token_from_browser)
        .await
        .context("auth thread panicked")??;

    let username = fetch_username(client_id, &token).await?;

    save_to_env(&token, &username)?;

    println!("\nAuthenticated as: {}", username);
    println!("Token saved to .env — you won't need to do this again.\n");

    Ok((token, username))
}

fn capture_token_from_browser() -> Result<String> {
    let listener = TcpListener::bind(format!("127.0.0.1:{}", REDIRECT_PORT)).context(format!(
        "Could not bind to port {} — is something else running on it?",
        REDIRECT_PORT
    ))?;

    println!(
        "Waiting for browser callback on http://localhost:{}...",
        REDIRECT_PORT
    );

    for stream in listener.incoming() {
        let mut stream = stream?;
        let mut reader = BufReader::new(&stream);

        let mut request_line = String::new();
        reader.read_line(&mut request_line)?;

        if request_line.starts_with("GET /token?value=") {
            let value = request_line
                .trim_start_matches("GET /token?value=")
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_string();

            let response = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK";
            stream.write_all(response.as_bytes())?;

            return Ok(value);
        } else {
            // First hit: serve the HTML
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{}",
                CALLBACK_HTML.len(),
                CALLBACK_HTML
            );
            stream.write_all(response.as_bytes())?;
        }
    }

    anyhow::bail!("listener closed before receiving token")
}

async fn fetch_username(client_id: &str, token: &str) -> Result<String> {
    let client = reqwest::Client::new();
    let resp: serde_json::Value = client
        .get("https://api.twitch.tv/helix/users")
        .header("Authorization", format!("Bearer {}", token))
        .header("Client-Id", client_id)
        .send()
        .await?
        .json()
        .await?;

    let login = resp["data"][0]["login"]
        .as_str()
        .context("Could not parse login from Twitch API response")?
        .to_string();

    Ok(login)
}

fn save_to_env(token: &str, username: &str) -> Result<()> {
    let mut contents = fs::read_to_string(".env").unwrap_or_default();

    set_env_var(&mut contents, "TWITCH_OAUTH_TOKEN", token);
    set_env_var(&mut contents, "TWITCH_NICK", username);

    fs::write(".env", &contents)?;

    // Also apply to the current process so we don't need to restart
    unsafe {
        env::set_var("TWITCH_OAUTH_TOKEN", token);
        env::set_var("TWITCH_NICK", username);
    }

    Ok(())
}

fn set_env_var(contents: &mut String, key: &str, value: &str) {
    let prefix = format!("{}=", key);
    if let Some(pos) = contents.find(&prefix) {
        let end = contents[pos..]
            .find('\n')
            .map(|i| pos + i + 1)
            .unwrap_or(contents.len());
        contents.replace_range(pos..end, &format!("{}={}\n", key, value));
    } else {
        if !contents.ends_with('\n') && !contents.is_empty() {
            contents.push('\n');
        }
        contents.push_str(&format!("{}={}\n", key, value));
    }
}
