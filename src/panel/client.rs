//! Talks to the control panel of the running service, for `klinke status`
//! and the like.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::instance::Running;
use crate::sonos::http_agent;

fn url(running: &Running, path: &str) -> Result<String> {
    let panel = running.panel.as_deref().context("the control panel is turned off (panel.enabled)")?;
    Ok(format!("{panel}{path}"))
}

fn read(mut response: ureq::http::Response<ureq::Body>) -> Result<Value> {
    let status = response.status();
    let text = response.body_mut().read_to_string().context("could not read the answer")?;
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if !status.is_success() {
        match value.get("error").and_then(Value::as_str) {
            Some(error) => bail!("{error}"),
            None => bail!("the running Klinke answered HTTP {}", status.as_u16()),
        }
    }
    Ok(value)
}

pub fn get(running: &Running, path: &str) -> Result<Value> {
    let response = http_agent(Duration::from_secs(10))
        .get(url(running, path)?)
        .call()
        .context("could not reach the running Klinke")?;
    read(response)
}

pub fn post(running: &Running, path: &str, body: &Value) -> Result<Value> {
    let response = http_agent(Duration::from_secs(10))
        .post(url(running, path)?)
        .header("Content-Type", "application/json")
        .send(body.to_string())
        .context("could not reach the running Klinke")?;
    read(response)
}
