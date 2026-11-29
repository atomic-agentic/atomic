// SPDX-License-Identifier: Apache-2.0

//! Lite atoms: one schema-constrained model call, with no thread, sandbox or
//! tools.
//!
//! A lite atom keeps the contract every atom has (the lowered output schema
//! constrains the answer, the answer is validated against the full contract,
//! and one repair turn follows a misfit), but it runs as a plain HTTP call
//! through atomic's own client rather than as a Codex thread. That client
//! speaks one of two OpenAI-compatible wires, chosen per endpoint:
//!
//! - **Chat Completions**, with `response_format: json_schema`. Local servers
//!   built on llama.cpp, vLLM or Ollama enforce the schema in decoding on this
//!   wire, while some of them accept the Responses API's `text.format` and
//!   ignore it.
//! - **The Responses API**, with `text.format: json_schema`, for OpenAI's own
//!   API.
//!
//! The repair turn is a second call that carries the first exchange plus the
//! correction, so a lite atom makes one call when its answer fits and two
//! when it needs the repair.

use crate::codex::{ModelEndpoint, ThreadReport, TurnSpec};
use crate::typed::AtomConfig;
use crate::usage::{Call, Limit, Outcome, Usage, meter_error};
use anyhow::{Context, anyhow, bail};
use serde_json::{Value, json};
use std::time::Duration;

/// How long one call may take before it fails, unless the runtime says
/// otherwise. Reasoning models on local hardware can think for minutes.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);

/// The name a structured-output schema is sent under.
const SCHEMA_NAME: &str = "output";

/// The API a lite atom's call goes through.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Wire {
    /// `POST {base}/chat/completions` with `response_format`.
    #[default]
    ChatCompletions,
    /// `POST {base}/responses` with `text.format`.
    Responses,
}

impl Wire {
    /// The wire for an endpoint that does not name one: the Responses API on
    /// OpenAI's own API, Chat Completions everywhere else, since that is the
    /// wire on which OpenAI-compatible servers enforce a schema.
    pub fn for_base_url(base_url: &str) -> Self {
        if is_openai_api(base_url) {
            Self::Responses
        } else {
            Self::ChatCompletions
        }
    }
}

/// The HTTP client a lite atom calls the model endpoint at `base_url` with,
/// every request bounded by `timeout`. It follows no redirect: a redirect
/// would resend the key, and reqwest keeps the `Authorization` header across
/// a change from `https` to `http` on the same host and port. An endpoint
/// on this machine over plain `http` goes by no proxy, since a proxy
/// variable such as `HTTP_PROXY` would otherwise carry the key there in
/// cleartext; any other endpoint uses the proxies the environment names.
pub fn model_client(
    base_url: &str,
    timeout: std::time::Duration,
) -> anyhow::Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none());
    if http_loopback(base_url) {
        builder = builder.no_proxy();
    }
    builder.build().context("build the HTTP client")
}

/// Whether `base_url` is plain `http` to this machine: see
/// [`http_loopback_host`].
pub(crate) fn http_loopback(base_url: &str) -> bool {
    http_loopback_host(base_url).is_some()
}

/// How a Codex atom's model client finds its proxy, which decides what
/// [`proxied_key`] can know of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyRules {
    /// The proxy variables, as reqwest reads them: Linux, with Codex's
    /// default.
    Variables,
    /// The proxy variables, as Codex's own resolver reads them: Linux, with
    /// Codex's `respect_system_proxy` feature on, which finds no platform
    /// settings there.
    CodexVariables,
    /// The proxy variables, and else the platform's settings, with
    /// `NO_PROXY` applied to both: another platform, with Codex's default.
    VariablesOrPlatform,
    /// The platform's settings and their own bypass list, which atomic
    /// cannot read, `NO_PROXY` not applied: another platform, with
    /// `respect_system_proxy` on.
    Platform,
}

impl ProxyRules {
    /// The rules on Linux (`linux`) or elsewhere, with Codex's
    /// `respect_system_proxy` feature on or off.
    pub fn for_codex(linux: bool, respect_system_proxy: bool) -> Self {
        match (linux, respect_system_proxy) {
            (true, false) => Self::Variables,
            (true, true) => Self::CodexVariables,
            (false, false) => Self::VariablesOrPlatform,
            (false, true) => Self::Platform,
        }
    }
}

/// Why a model call carrying a key to `base_url` would hand that key to a
/// proxy in cleartext, if it would or may: the endpoint is plain `http` on
/// this machine (see [`http_loopback_host`]) and, by `rules`, the client
/// would or may send the call by a proxy. A Codex atom's client cannot be
/// told to skip proxies, so its turn is refused rather than sent.
///
/// Whether the variables `var` reads name a proxy for the call is asked of
/// the matcher reqwest's client uses, built from them as the rules read
/// them. Where the platform's settings may also name one, the call is
/// refused unless `NO_PROXY` exempts the host, and where they alone decide,
/// it is always refused, since what they would do cannot be asked.
pub fn proxied_key(
    base_url: &str,
    var: &dyn Fn(&str) -> Option<String>,
    rules: ProxyRules,
) -> Option<String> {
    proxied_secret(
        base_url,
        Carried {
            what: "the model endpoint",
            secret: "its API key",
            https: true,
        },
        var,
        rules,
    )
}

/// What a request a proxy might carry holds, as [`proxied_secret`] names
/// it.
#[derive(Clone, Copy, Debug)]
pub struct Carried<'a> {
    /// What the request goes to, such as `the model endpoint`.
    pub what: &'a str,
    /// The secret it carries, such as `its API key`.
    pub secret: &'a str,
    /// Whether an https endpoint is a way out to name.
    pub https: bool,
}

/// [`proxied_key`] for any request that carries a secret to `base_url`:
/// why a proxy would or may carry `carried.secret` there in cleartext.
pub fn proxied_secret(
    base_url: &str,
    carried: Carried<'_>,
    var: &dyn Fn(&str) -> Option<String>,
    rules: ProxyRules,
) -> Option<String> {
    use hyper_util::client::proxy::matcher::Matcher;
    let Carried {
        what,
        secret,
        https,
    } = carried;
    let host = http_loopback_host(base_url)?;
    // The URI as the client sends it: parsed, so normalized, first. One that
    // does not parse is never sent, so there is nothing to refuse.
    let uri: http::Uri = reqwest::Url::parse(base_url).ok()?.as_str().parse().ok()?;
    let plain = format!("{what} {base_url} is plain http on this machine");
    let or_https = if https {
        ", or use an https endpoint"
    } else {
        ""
    };
    let fix = format!("set NO_PROXY to include {host}{or_https}");
    if rules == ProxyRules::Platform {
        return Some(format!(
            "{plain}, and Codex's respect_system_proxy feature has the system's proxy settings, \
             which atomic cannot read and NO_PROXY does not change, decide whether a proxy \
             carries {secret} in cleartext; turn respect_system_proxy off{or_https}"
        ));
    }
    // The first variable of each pair that is set, even empty, is the one
    // read: reqwest's rule, and Codex's resolver's.
    let first = |names: [&'static str; 2]| {
        names
            .into_iter()
            .find_map(|name| var(name).map(|value| (name, value)))
    };
    let http = first(["HTTP_PROXY", "http_proxy"]);
    let all = first(["ALL_PROXY", "all_proxy"]);
    let no = first(["NO_PROXY", "no_proxy"])
        .map(|(_, v)| v)
        .unwrap_or_default();
    let exempt = Matcher::builder()
        .http("proxy.invalid:3128")
        .no(no.as_str())
        .build()
        .intercept(&uri)
        .is_none();
    let named = |from: &str| {
        Some(format!(
            "{plain}, and {from} names a proxy that would carry {secret} there in cleartext; \
             {fix}"
        ))
    };
    if rules == ProxyRules::CodexVariables {
        // Codex's resolver takes the HTTP_PROXY pair's value, else the
        // ALL_PROXY pair's, when it is not empty, as the one proxy for every
        // scheme, and parses it more leniently than the matcher below would
        // (it trims spaces and drops tabs and line breaks). Any value it
        // takes counts as naming a proxy: one Codex cannot use fails its
        // client before anything is sent, so refusing it costs nothing.
        let taken = [&http, &all]
            .into_iter()
            .flatten()
            .find(|(_, value)| !value.is_empty());
        return match taken {
            Some((from, _)) if !exempt => named(from),
            _ => None,
        };
    }
    let value = |pair: &Option<(&str, String)>| pair.as_ref().map(|(_, v)| v.clone());
    let matcher = Matcher::builder()
        .http(value(&http).unwrap_or_default())
        .all(value(&all).unwrap_or_default())
        .no(no.as_str())
        .build();
    if matcher.intercept(&uri).is_some() {
        // The variable the proxy came from: HTTP_PROXY's pair when it names
        // one, else ALL_PROXY's.
        let from = [http, all]
            .into_iter()
            .flatten()
            .find(|(_, value)| {
                Matcher::builder()
                    .http(value.as_str())
                    .build()
                    .intercept(&uri)
                    .is_some()
            })
            .map_or("a proxy variable", |(name, _)| name);
        return named(from);
    }
    if rules == ProxyRules::VariablesOrPlatform && !exempt {
        return Some(format!(
            "{plain}, and the system's proxy settings, which atomic cannot read, may carry \
             {secret} to a proxy in cleartext; {fix}"
        ));
    }
    None
}

/// The host of `base_url` as the client matches it against `NO_PROXY`
/// (lower case, an address without brackets, a trailing dot kept), when it
/// is plain `http` to this machine: a loopback address, an unspecified one
/// (`0.0.0.0` or `[::]`, which connect here), either as an IPv4-mapped IPv6
/// address, or `localhost`.
fn http_loopback_host(base_url: &str) -> Option<String> {
    let url = reqwest::Url::parse(base_url).ok()?;
    let host = url.host_str().filter(|_| url.scheme() == "http")?;
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    let here = |ip: std::net::IpAddr| ip.is_loopback() || ip.is_unspecified();
    let local = match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V6(v6)) if v6.to_ipv4_mapped().is_some_and(|v4| here(v4.into())) => {
            true
        }
        Ok(ip) => here(ip),
        Err(_) => {
            let name = host.trim_end_matches('.');
            name == "localhost" || name.ends_with(".localhost")
        }
    };
    local.then_some(host)
}

/// Whether `base_url` is OpenAI's own API, the one endpoint known to enforce
/// a Responses API structured-output schema in decoding. Other servers may
/// accept the schema on that API and ignore it.
pub fn is_openai_api(base_url: &str) -> bool {
    let host = base_url
        .split_once("://")
        .map_or(base_url, |(_, rest)| rest)
        .split(['/', ':'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    host == "api.openai.com"
}

/// Where and with what model lite atoms run.
#[derive(Clone, Debug)]
pub struct LiteRuntime {
    /// The model endpoint.
    pub endpoint: ModelEndpoint,
    /// The API to call it through.
    pub wire: Wire,
    /// The project's default run settings. Only the model applies to a lite
    /// atom: it has no sandbox, network or tools.
    pub defaults: AtomConfig,
    /// How long one call may take.
    pub timeout: Duration,
    /// The artifact store outputs' references are checked against.
    pub artifacts: crate::runtime::Artifacts,
    /// What admits and settles each call (see [`crate::usage`]).
    pub meter: crate::usage::Metering,
    /// The request field the endpoint reads a call's output limit from, or
    /// `None` to tell from the endpoint's URL ([`LimitField::for_endpoint`]).
    /// Set it for a gateway or a server the URL does not identify.
    pub limit_field: Option<LimitField>,
}

impl LiteRuntime {
    /// A runtime on `endpoint`, with the wire [`Wire::for_base_url`] picks,
    /// the default timeout and no artifact store.
    pub fn new(endpoint: ModelEndpoint, defaults: AtomConfig) -> Self {
        Self {
            wire: Wire::for_base_url(&endpoint.base_url),
            endpoint,
            defaults,
            timeout: DEFAULT_TIMEOUT,
            artifacts: crate::runtime::Artifacts::none(),
            meter: crate::usage::Metering::none(),
            limit_field: None,
        }
    }
}

/// One message of the exchange so far.
#[derive(Clone, Copy)]
enum Role {
    User,
    Assistant,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

/// What one call returned.
struct Answer {
    text: String,
    id: String,
}

/// How one call ended: its answer or why there is none, and the usage the
/// provider reported, read before the answer is judged, so a refusal or a
/// cut-off answer still settles what it spent. `None` when nothing that can
/// be read was reported: such a call is settled as unknown, never as free.
struct Called {
    answer: anyhow::Result<Answer>,
    usage: Option<Usage>,
}

/// The request field a call's output limit is sent in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitField {
    /// `max_tokens`: Chat Completions on llama.cpp, vLLM, Ollama and other
    /// OpenAI-compatible servers.
    MaxTokens,
    /// `max_completion_tokens`: Chat Completions on OpenAI's and Azure
    /// OpenAI's own APIs, where reasoning models refuse `max_tokens`.
    MaxCompletionTokens,
    /// `max_output_tokens`: the Responses API.
    MaxOutputTokens,
}

impl LimitField {
    /// The field for `wire` at `base_url`.
    pub fn for_endpoint(wire: Wire, base_url: &str) -> Self {
        match wire {
            Wire::Responses => Self::MaxOutputTokens,
            Wire::ChatCompletions if reads_max_completion_tokens(base_url) => {
                Self::MaxCompletionTokens
            }
            Wire::ChatCompletions => Self::MaxTokens,
        }
    }

    /// Its name in the request body.
    pub fn name(self) -> &'static str {
        match self {
            Self::MaxTokens => "max_tokens",
            Self::MaxCompletionTokens => "max_completion_tokens",
            Self::MaxOutputTokens => "max_output_tokens",
        }
    }
}

/// Whether `base_url` is OpenAI's own API, in any region, or an Azure
/// OpenAI or Azure AI resource, in any cloud: the endpoints whose Chat
/// Completions read `max_completion_tokens`, and whose reasoning models
/// refuse `max_tokens`.
fn reads_max_completion_tokens(base_url: &str) -> bool {
    let host = base_url
        .split_once("://")
        .map_or(base_url, |(_, rest)| rest)
        .split(['/', ':'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    host == "api.openai.com"
        || host.ends_with(".api.openai.com")
        || [
            ".openai.azure.com",
            ".openai.azure.us",
            ".openai.azure.cn",
            ".cognitiveservices.azure.com",
            ".services.ai.azure.com",
        ]
        .iter()
        .any(|suffix| host.ends_with(suffix))
}

/// Call the model with `first`, then, after each answer, with the follow-up
/// turn `next` returns, carrying the exchange so far, until it returns `None`.
/// Returns the last answer and a report whose `thread_id` is the provider's id
/// for the last response. As with [`crate::codex::converse`], follow-up turns
/// keep the first turn's instructions and model.
pub async fn converse<F>(
    runtime: &LiteRuntime,
    first: &TurnSpec,
    mut next: F,
) -> anyhow::Result<(String, ThreadReport)>
where
    F: FnMut(&str) -> Option<TurnSpec>,
{
    converse_async(runtime, first, |answer| std::future::ready(next(&answer))).await
}

/// As [`converse`], with an asynchronous check between turns, such as an
/// atom's validators running in the compiler worker.
pub async fn converse_async<F, Fut>(
    runtime: &LiteRuntime,
    first: &TurnSpec,
    mut next: F,
) -> anyhow::Result<(String, ThreadReport)>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Option<TurnSpec>>,
{
    if runtime.endpoint.sign_in.is_some() {
        bail!(
            "a lite atom calls a model API itself, and a ChatGPT sign-in serves Codex atoms \
             only: set ATOMIC_MODEL_BASE_URL and ATOMIC_MODEL to an OpenAI-compatible endpoint \
             for it, and ATOMIC_MODEL_API_KEY_ENV to the variable holding its key if it needs one"
        );
    }
    let model = first
        .model
        .clone()
        .unwrap_or_else(|| runtime.endpoint.model.clone());
    let key = match &runtime.endpoint.api_key_env {
        Some(var) => Some(
            std::env::var(var)
                .with_context(|| format!("read the API key from the environment variable {var}"))?,
        ),
        None => None,
    };
    let client = model_client(&runtime.endpoint.base_url, runtime.timeout)?;

    let mut exchange = vec![(Role::User, first.prompt.clone())];
    let mut schema = first.output_schema.clone();
    let mut report = ThreadReport {
        thread_id: String::new(),
        turns: 0,
        input_tokens: 0,
        output_tokens: 0,
        total_tokens: 0,
    };
    let mut index = 0;
    loop {
        // The request without its output limit, for an upper bound on its
        // input tokens; the limit adds a few bytes the slack covers.
        let unlimited = request_body(
            runtime,
            &model,
            first.developer_instructions.as_deref(),
            &exchange,
            schema.as_ref(),
            None,
        );
        let input_bound = serde_json::to_vec(&unlimited)
            .map(|b| b.len() as u64 + 64)
            .ok();
        // Admitted before it is dispatched, settled once after.
        let (ticket, limit) = runtime
            .meter
            .admit(Call {
                index,
                model: model.clone(),
                input_bound,
                turn: false,
                work: false,
                longest: None,
            })
            .await
            .map_err(meter_error)?;
        index += 1;
        // Opened once the call is admitted, so a refused call exports none.
        let span = crate::spans::hold(crate::usage::call_span(
            &model,
            crate::usage::provider_name(&runtime.endpoint.base_url),
        ));
        let called = span
            .run(call(
                &client,
                runtime,
                key.as_deref(),
                &model,
                first.developer_instructions.as_deref(),
                &exchange,
                schema.as_ref(),
                &limit,
            ))
            .await;
        if let (Some(usage), Some(span)) = (&called.usage, span.span()) {
            crate::usage::record_usage(&span, usage);
        }
        if let (Err(e), Some(span)) = (&called.answer, span.span()) {
            // What this call says of itself, for this step's span and its
            // run's, which never hear this error (see [`crate::usage::Why`]).
            crate::usage::note_step_failure(e);
            crate::usage::record_error(&span, e);
        }
        span.end();
        let outcome = match (&called.answer, called.usage) {
            // What the provider reported, whatever it answered.
            (_, Some(usage)) => Outcome::Reported(usage),
            // A connection that was never made sent nothing.
            (Err(e), None) if never_sent(e) => Outcome::NotDispatched,
            // Anything else spent something unknown: it stays charged at its
            // reservation.
            (_, None) => Outcome::Unknown,
        };
        runtime
            .meter
            .settle(ticket, outcome)
            .await
            .map_err(meter_error)?;
        let answer = called.answer?;
        report.thread_id = answer.id;
        report.turns += 1;
        if let Some(usage) = called.usage {
            report.input_tokens += usage.input_tokens;
            report.output_tokens += usage.output_tokens;
            report.total_tokens += usage.total();
        }
        match next(answer.text.clone()).await {
            Some(follow_up) => {
                exchange.push((Role::Assistant, answer.text));
                exchange.push((Role::User, follow_up.prompt));
                schema = follow_up.output_schema;
            }
            None => return Ok((answer.text, report)),
        }
    }
}

/// Whether `e` shows the request never left this process: the connection
/// to the provider was never made.
fn never_sent(e: &anyhow::Error) -> bool {
    e.chain()
        .filter_map(|c| c.downcast_ref::<reqwest::Error>())
        .any(reqwest::Error::is_connect)
}

/// The body of one call on `runtime`'s wire, with `output_limit` as its
/// output limit, in the field its endpoint reads, if one is given.
fn request_body(
    runtime: &LiteRuntime,
    model: &str,
    developer: Option<&str>,
    exchange: &[(Role, String)],
    schema: Option<&Value>,
    output_limit: Option<u64>,
) -> Value {
    let mut body = match runtime.wire {
        Wire::ChatCompletions => chat_request(model, developer, exchange, schema),
        Wire::Responses => responses_request(model, developer, exchange, schema),
    };
    if let Some(limit) = output_limit {
        let field = runtime
            .limit_field
            .unwrap_or_else(|| LimitField::for_endpoint(runtime.wire, &runtime.endpoint.base_url));
        body[field.name()] = json!(limit);
    }
    body
}

/// Make one call on the runtime's wire, held to `limit`: its output limit is
/// sent with it, and it is cut off when its time runs out.
#[allow(clippy::too_many_arguments)]
async fn call(
    client: &reqwest::Client,
    runtime: &LiteRuntime,
    key: Option<&str>,
    model: &str,
    developer: Option<&str>,
    exchange: &[(Role, String)],
    schema: Option<&Value>,
    limit: &Limit,
) -> Called {
    let base = runtime.endpoint.base_url.trim_end_matches('/');
    let url = match runtime.wire {
        Wire::ChatCompletions => format!("{base}/chat/completions"),
        Wire::Responses => format!("{base}/responses"),
    };
    let body = request_body(
        runtime,
        model,
        developer,
        exchange,
        schema,
        limit.output_tokens,
    );
    let time = limit.time_within(runtime.timeout);
    let mut request = client.post(&url).json(&body);
    if let Some(key) = key {
        request = request.bearer_auth(key);
    }
    // The whole exchange, the body's read included, is held to the time.
    let exchanged = tokio::time::timeout(time, async {
        let response = request
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        let status = response.status();
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let bytes = crate::http_tools::read_bounded(response)
            .await
            .map_err(|reason| anyhow!("read the response from {url}: {reason}"))?;
        let text = String::from_utf8(bytes).with_context(|| format!("read UTF-8 from {url}"))?;
        anyhow::Ok((status, location, text))
    })
    .await;
    let failed = |answer: anyhow::Error| Called {
        answer: Err(answer),
        usage: None,
    };
    let (status, location, text) = match exchanged {
        Ok(Ok(done)) => done,
        Ok(Err(e)) => return failed(e),
        Err(_) => {
            return failed(anyhow!(
                "POST {url}: cut off after {} ms, the call's reserved time",
                time.as_millis()
            ));
        }
    };
    let value: Option<Value> = serde_json::from_str(&text).ok();
    // The usage first: whatever the answer is, what it spent is settled.
    let usage = value.as_ref().and_then(|v| match runtime.wire {
        Wire::ChatCompletions => usage_of(v, "prompt_tokens", "completion_tokens"),
        Wire::Responses => usage_of(v, "input_tokens", "output_tokens"),
    });
    let answer = if !status.is_success() {
        let answered =
            anyhow::Error::from(ProviderError::answered(&url, status, &text, value.as_ref()));
        match redirect_advice(base, &url, status, location.as_deref()) {
            Some(advice) => Err(answered.context(format!("POST {url}: {advice}"))),
            None => Err(answered),
        }
    } else {
        match &value {
            None => Err(anyhow!(
                "POST {url}: the response is not JSON: {}",
                excerpt(&text)
            )),
            Some(value) => match runtime.wire {
                Wire::ChatCompletions => chat_answer(value),
                Wire::Responses => responses_answer(value),
            }
            .with_context(|| format!("POST {url}")),
        }
    };
    Called { answer, usage }
}

/// The longest redirect target an error repeats, in characters.
const MAX_REDIRECT_SAID: usize = 256;

/// What to say of a redirect answering the call to `url`, under the endpoint
/// `base`, when `status` is a redirect with a `location`: where it points,
/// without a query, a fragment or credentials, which can carry a signature or
/// a token, and cut to [`MAX_REDIRECT_SAID`] characters. The base URL to set
/// instead is suggested only for a redirect on the same host, no weaker in
/// scheme, whose path keeps the call's own; a move to plain `http` or to
/// another host is said as such, and anything else gets no suggestion.
fn redirect_advice(
    base: &str,
    url: &str,
    status: reqwest::StatusCode,
    location: Option<&str>,
) -> Option<String> {
    if !status.is_redirection() {
        return None;
    }
    let from = reqwest::Url::parse(url).ok()?;
    let mut target = from.join(location?).ok()?;
    target.set_query(None);
    target.set_fragment(None);
    let _ = target.set_username("");
    let _ = target.set_password(None);
    let said = |text: &str| match text.char_indices().nth(MAX_REDIRECT_SAID) {
        Some((cut, _)) => format!("{}...", &text[..cut]),
        None => text.to_owned(),
    };
    let target_text = target.to_string();
    let mut advice = format!(
        "the endpoint redirects to {}; atomic does not follow a redirect with the key",
        said(&target_text)
    );
    let call = url.strip_prefix(base).unwrap_or_default();
    if from.scheme() == "https" && target.scheme() != "https" {
        advice.push_str("; the redirect gives up https, which would expose the key");
    } else if target.host_str() != from.host_str() {
        advice.push_str("; the redirect is to another host");
    } else if let Some(moved) = target_text.strip_suffix(call).filter(|_| !call.is_empty()) {
        advice.push_str(&format!("; set model.base_url to {}", said(moved)));
    }
    Some(advice)
}

/// A provider's answer that is not a success: its status, the start of its
/// body, and the type of error the body names, if it names one.
#[derive(Debug, thiserror::Error)]
#[error("POST {url}: {status}: {excerpt}")]
pub(crate) struct ProviderError {
    url: String,
    /// The status, as `401 Unauthorized`.
    status: String,
    /// The status's code.
    pub(crate) code: u16,
    /// The error's type, from the body (see [`error_kind`]).
    kind: Option<String>,
    /// The start of the body, redacted.
    excerpt: String,
}

impl ProviderError {
    /// A provider's failure as its status and body say it: `value` is the
    /// body read as JSON, when it is, and names the error's type if it names
    /// one (see [`error_kind`]); `body` is its text, of which the excerpt is
    /// the start. One constructor for the answer that came in and for the
    /// one a test wants without a server.
    fn answered(url: &str, status: reqwest::StatusCode, body: &str, value: Option<&Value>) -> Self {
        ProviderError {
            url: url.to_owned(),
            status: status.to_string(),
            code: status.as_u16(),
            kind: value.and_then(error_kind),
            excerpt: excerpt(body),
        }
    }

    /// What a trace says of it: the status and the error's type, none of
    /// the provider's own text.
    pub(crate) fn summary(&self) -> String {
        match &self.kind {
            Some(kind) => format!("{}: {kind}", self.status),
            None => self.status.clone(),
        }
    }
}

/// A provider's failure as [`post`] makes it of a status and a body, for a
/// test that wants one without a server to answer it. A number that is not a
/// status is the test's mistake, and is said as one rather than answered with
/// another.
#[cfg(any(test, feature = "fake-model"))]
pub(crate) fn provider_failure(url: &str, status: u16, body: &str) -> anyhow::Error {
    let answered = reqwest::StatusCode::from_u16(status)
        .unwrap_or_else(|_| panic!("{status} is not a status a provider can answer with"));
    let value = serde_json::from_str::<Value>(body).ok();
    ProviderError::answered(url, answered, body, value.as_ref()).into()
}

/// The type of error an OpenAI-style body names, `error.type` or else
/// `error.code`, when it reads as one: see [`is_error_kind`]. Anything
/// else is the provider's own text.
fn error_kind(body: &Value) -> Option<String> {
    let error = body.get("error")?;
    ["type", "code"].iter().find_map(|field| {
        let kind = error.get(*field)?.as_str()?;
        is_error_kind(kind).then(|| kind.to_owned())
    })
}

/// Whether `kind` reads as an error's type, such as `invalid_request_error`,
/// `rate_limit_exceeded` or `overloaded`, and not as a key: a lower-case
/// letter first, at most 40 lower-case letters, digits and `_`, an
/// underscore if it has digits, and at most three digits. A key's mixed
/// case, dashed prefix or run of digits fails it; one of letters alone
/// passes any test of shape, and the redaction of the span's summary is
/// what catches it.
fn is_error_kind(kind: &str) -> bool {
    let b = kind.as_bytes();
    let lower = |c: &u8| c.is_ascii_lowercase();
    let digits = b.iter().filter(|c| c.is_ascii_digit()).count();
    b.first().is_some_and(lower)
        && b.len() <= 40
        && b.iter()
            .all(|c| lower(c) || c.is_ascii_digit() || *c == b'_')
        && (b.contains(&b'_') || digits == 0)
        && digits <= 3
}

/// An answer the provider cut off at its output limit: not an answer that
/// misfits its schema, so it gets no repair turn.
#[derive(Debug, thiserror::Error)]
#[error(
    "the answer was cut off at the call's output limit ({0}); raise the call bound's \
     output tokens, or ask for less"
)]
pub struct Truncated(String);

fn chat_request(
    model: &str,
    developer: Option<&str>,
    exchange: &[(Role, String)],
    schema: Option<&Value>,
) -> Value {
    // `system`, not `developer`: every OpenAI-compatible server knows it.
    let messages: Vec<Value> = developer
        .map(|d| json!({"role": "system", "content": d}))
        .into_iter()
        .chain(
            exchange
                .iter()
                .map(|(role, text)| json!({"role": role.as_str(), "content": text})),
        )
        .collect();
    let mut body = json!({"model": model, "messages": messages, "stream": false});
    if let Some(schema) = schema {
        body["response_format"] = json!({
            "type": "json_schema",
            "json_schema": {"name": SCHEMA_NAME, "strict": true, "schema": schema}
        });
    }
    body
}

fn responses_request(
    model: &str,
    developer: Option<&str>,
    exchange: &[(Role, String)],
    schema: Option<&Value>,
) -> Value {
    let input: Vec<Value> = exchange
        .iter()
        .map(|(role, text)| json!({"role": role.as_str(), "content": text}))
        .collect();
    let mut body = json!({"model": model, "input": input, "stream": false, "store": false});
    if let Some(developer) = developer {
        body["instructions"] = json!(developer);
    }
    if let Some(schema) = schema {
        body["text"] = json!({
            "format": {"type": "json_schema", "name": SCHEMA_NAME, "strict": true, "schema": schema}
        });
    }
    body
}

/// The usage in a response's `usage` object, read through its `input` and
/// `output` fields; `None` when the object or either field is missing or
/// not a count.
fn usage_of(value: &Value, input: &str, output: &str) -> Option<Usage> {
    let usage = value.get("usage")?;
    let count = |field: &str| usage.get(field).and_then(Value::as_i64).filter(|n| *n >= 0);
    Some(Usage {
        input_tokens: count(input)?,
        output_tokens: count(output)?,
    })
}

fn chat_answer(value: &Value) -> anyhow::Result<Answer> {
    if let Some(reason) = value
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .filter(|r| *r == "length")
    {
        return Err(Truncated(format!("finish_reason {reason}")).into());
    }
    let message = value
        .pointer("/choices/0/message")
        .ok_or_else(|| anyhow!("the response has no choices[0].message"))?;
    if let Some(refusal) = message.get("refusal").and_then(Value::as_str) {
        bail!("the model refused: {refusal}");
    }
    let text = message
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("choices[0].message has no text content"))?;
    Ok(Answer {
        text: text.to_owned(),
        id: value
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    })
}

fn responses_answer(value: &Value) -> anyhow::Result<Answer> {
    if value.get("status").and_then(Value::as_str) == Some("incomplete") {
        let why = value
            .pointer("/incomplete_details/reason")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        // Only an answer stopped at its output limit is truncated; any
        // other stop, such as a content filter, is the provider's own.
        if why == "max_output_tokens" {
            return Err(Truncated(format!("status incomplete: {why}")).into());
        }
        bail!("the provider stopped the answer before it was complete: {why}");
    }
    let mut text = String::new();
    let mut messages = 0;
    for item in value
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|i| i.get("type").and_then(Value::as_str) == Some("message"))
    {
        messages += 1;
        for part in item
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            match part.get("type").and_then(Value::as_str) {
                Some("output_text") => {
                    text.push_str(part.get("text").and_then(Value::as_str).unwrap_or_default());
                }
                Some("refusal") => bail!(
                    "the model refused: {}",
                    part.get("refusal")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                ),
                _ => {}
            }
        }
    }
    if messages == 0 {
        bail!(
            "the response has no message (status {})",
            value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
        );
    }
    Ok(Answer {
        text,
        id: value
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    })
}

/// The start of a response body, for an error message.
/// The start of a provider's response, for an error message, with any
/// secret it echoes redacted first, so the cut cannot hide one.
fn excerpt(text: &str) -> String {
    // Bounded, redacted (as JSON when it is JSON), then cut.
    crate::redact::excerpt(text, 500)
}

#[cfg(test)]
mod tests;
