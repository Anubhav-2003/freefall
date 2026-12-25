//! Live mode in a session: `live.start` and `live.stop`, and the [`Host`] the
//! live agent acts through (`server/session.py`, "live mode"). Every action
//! takes the one acting turn and runs as a direct line does: same gate, same
//! confirmation, same acknowledgement.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use freefall_brain_api::{BoxFuture, Frame};
use freefall_engine::FrameRing;
use freefall_live::{Agent, Delegated, Host, Resolver, TurnHeld, fallbacks, make_backend};
use freefall_providers::{Config as Providers, get_decider, get_provider, redact, split_spec};
use serde_json::{Map, Value, json};
use tokio::task::JoinHandle;

use crate::Message;
use crate::run::Failure;
use crate::session::{Session, log};
use crate::utterance;

const AX_TIMEOUT: Duration = Duration::from_secs(2);
/// How long stop waits for cancelled Live tools to send their reply.
const TOOL_STOP_WAIT: Duration = Duration::from_secs(2);
const BUSY: &str = "busy: another action is running (task stop to cancel it)";

#[derive(Default)]
pub(crate) struct LiveState {
    pub agent: Option<Rc<Agent>>,
    /// Start attempts so far: a late end of an older Live is not news.
    starts: u64,
    /// A Live `act` or `draw` batch holds the turn.
    pub acting: bool,
}

/// May a client other than the app pick `spec` (`safety/egress.py`)? Only
/// what the user configured, or what stays on this computer.
fn allowed(spec: &str, providers: &Providers) -> Result<String, String> {
    let spec = spec.trim();
    if spec.is_empty() || spec.chars().count() > 256 {
        return Err("invalid live provider".into());
    }
    let cloud = spec.to_lowercase().ends_with(":cloud") || spec.to_lowercase().ends_with("-cloud");
    let configured: Vec<&str> = std::iter::once(&providers.live_provider)
        .chain(&providers.allowed_providers)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let same = |a: &&str| {
        if *a == "*" {
            return true;
        }
        if cloud {
            return spec == *a;
        }
        let ((vendor, model), (a_vendor, a_model)) = (split_spec(spec), split_spec(a));
        !a_vendor.is_empty() && vendor == a_vendor && (a_model.is_empty() || model == a_model)
    };
    if configured.iter().any(same) || providers.is_local(false, spec) {
        return Ok(spec.into());
    }
    let list: Vec<String> = configured.iter().map(|a| format!("'{a}'")).collect();
    Err(format!(
        "live provider '{spec}' is not allowed: a caller can choose only {} (add others to allowed_providers in your \
         config) or one that stays on this computer",
        list.join(", ")
    ))
}

/// Speech recognition on this computer means the voice stays on it.
fn voice_stays_local(stt: &str) -> bool {
    matches!(
        split_spec(stt).0.as_str(),
        "whisper-local" | "parakeet" | "canary" | "whisper"
    )
}

/// One line for the app when Live does not start.
fn start_reason(error: &str, spec: &str, providers: &Providers) -> String {
    let key = match split_spec(spec).0.as_str() {
        "gemini-live" => Some(("Gemini", "GEMINI_API_KEY")),
        "openai-realtime" | "realtime" | "openai" => Some(("OpenAI", "OPENAI_API_KEY")),
        _ => None,
    };
    if let Some((company, account)) = key
        && error.starts_with("no ")
        && error.contains("API key")
    {
        return format!(
            "Live needs a {company} API key: add one in Settings > Models ({account}), then turn Live on again"
        );
    }
    let text = redact::redact(&format!("ProviderError: {error}"), providers);
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    text.chars().take(300).collect()
}

/// The grounding model, when it can be made. The native computer-use tool is
/// not ported: the same model is asked for a `click X Y` line.
fn grounder(providers: &Providers) -> Option<Rc<dyn freefall_brain_api::Provider>> {
    if providers.grounder.is_empty() {
        return None;
    }
    let (vendor, model) = split_spec(&providers.grounder);
    let spec = if vendor == "gemini-computer-use" {
        format!("gemini:{model}")
    } else {
        providers.grounder.clone()
    };
    get_provider(&spec, providers).ok()
}

impl Session {
    pub(crate) fn live_agent(&self) -> Option<Rc<Agent>> {
        self.st.borrow().live.agent.clone()
    }

    pub(crate) async fn live_start(self: &Rc<Self>, data: &Map<String, Value>) -> Result<(), Failure> {
        let picked = match data.get("provider") {
            None | Some(Value::Null) => "",
            Some(v) => v.as_str().ok_or(Failure::Bad)?,
        };
        let speak = data.get("speak") == Some(&Value::Bool(true));
        if self.live_agent().is_some() {
            return Ok(());
        }
        let starts = {
            let mut st = self.st.borrow_mut();
            st.live.starts += 1; // before any await or refusal
            st.live.starts
        };
        let providers = &self.cfg.providers;
        let off = |provider: &str, error: &str| {
            self.emit("live.state", json!({"on": false, "provider": provider, "error": error}));
        };
        let mut spec = if picked.is_empty() {
            providers.live_provider.clone()
        } else {
            picked.into()
        };
        // The app that started the brain sends the user's choice; any other
        // client picks only what the brain's config allows.
        if !picked.is_empty() && !self.owner {
            match allowed(picked, providers) {
                Ok(s) => spec = s,
                Err(why) => {
                    log(&format!("refused live.start: {why}"));
                    let shown: String = picked.chars().take(256).collect();
                    off(&redact::redact(&shown, providers), &why);
                    return Ok(());
                }
            }
        }
        if voice_stays_local(&self.cfg.stt) && split_spec(&spec).0 != "fake" {
            let why = format!("{} is in use on this Mac", self.cfg.stt);
            off(&spec, &format!("{why}: Live mode would stream your voice to its model"));
            return Err(Failure::Bad);
        }
        // The chosen model first, then the same company's fallbacks.
        let mut candidates = vec![spec.clone()];
        candidates.extend(
            fallbacks(&spec)
                .iter()
                .filter(|alt| self.owner || allowed(alt, providers).is_ok())
                .map(|alt| alt.to_string()),
        );
        let mut first_reason = String::new();
        for (n, candidate) in candidates.iter().enumerate() {
            let started = async {
                let backend = make_backend(candidate, providers, providers.live_silence_ms)?;
                let decider = get_decider(&providers.decider, providers).ok();
                let resolver = Resolver::new(grounder(providers), decider.clone());
                let host = Rc::new(LiveHost {
                    s: self.clone(),
                    start: starts,
                });
                let agent = Agent::new(host, backend, resolver, decider, speak);
                match agent.start().await {
                    Ok(()) => Ok(agent),
                    Err(why) => {
                        agent.close().await;
                        Err(why)
                    }
                }
            };
            match started.await {
                Ok(agent) => {
                    if n > 0 {
                        log(&format!(
                            "Live: {} did not connect; using {} (same company)",
                            redact::redact(&spec, providers),
                            agent.backend().name()
                        ));
                    }
                    let data = json!({"on": true, "provider": agent.backend().name(),
                                      "fps": agent.backend().max_fps(), "audio_rate": freefall_live::RATE});
                    self.st.borrow_mut().live.agent = Some(agent);
                    self.drop_audio();
                    self.emit("live.state", data);
                    // Listening tells clients to drop pending commands and
                    // release held input.
                    if !self.turn_busy() {
                        self.label("Listening");
                    }
                    return Ok(());
                }
                Err(why) => {
                    let reason = start_reason(&why, candidate, providers);
                    log(&format!(
                        "Live startup failed ({}): {reason}",
                        redact::redact(candidate, providers)
                    ));
                    if first_reason.is_empty() {
                        first_reason = reason;
                    }
                }
            }
        }
        off(&redact::redact(&spec, providers), &first_reason);
        Ok(())
    }

    /// `why`: it ended on its own, and this is what the app is told.
    pub(crate) async fn live_stop(self: &Rc<Self>, notify: bool, why: Option<&str>) {
        let (agent, starts) = {
            let mut st = self.st.borrow_mut();
            (st.live.agent.take(), st.live.starts)
        };
        let Some(agent) = agent else { return };
        // A job Live delegated ends with it.
        if agent.close().await && self.planning_busy() {
            self.stop(false).await;
            self.publish_tasks();
        }
        log(&format!("live: {}", agent.summary()));
        let same = {
            let st = self.st.borrow();
            st.live.agent.is_none() && st.live.starts == starts
        };
        if notify && same {
            let mut data = json!({"on": false, "provider": agent.backend().name()});
            if let Some(why) = why {
                data["error"] = why.into();
            }
            self.emit("live.state", data);
        }
    }

    /// Cancel Live's tools, for a stop; wait for them with [`Self::live_wait`].
    pub(crate) fn live_cancel(&self) -> Vec<JoinHandle<()>> {
        self.live_agent().map_or_else(Vec::new, |a| a.cancel_tools())
    }

    /// A cancelled tool lets go of the turn at once, then sends its reply: a
    /// stalled model socket holds that for only so long.
    pub(crate) async fn live_wait(tools: Vec<JoinHandle<()>>) {
        let _ = tokio::time::timeout(TOOL_STOP_WAIT, async {
            for tool in tools {
                let _ = tool.await;
            }
        })
        .await;
    }

    /// A planner task, a list, a stop or a Live batch owns the turn.
    pub(crate) fn turn_busy(&self) -> bool {
        let stopping = self.st.borrow().stopping;
        stopping || self.idle().is_err()
    }

    /// The same path as a direct line: the mode, the held screen, the gate,
    /// the confirmation and the client's acknowledgement.
    async fn live_lines(self: &Rc<Self>, lines: &[String]) -> Result<Vec<String>, String> {
        let (mode, held) = {
            let st = self.st.borrow();
            (st.mode.clone(), st.frames_held.is_some())
        };
        self.validate_mode(&mode)
            .map_err(|_| "error: this mode is not available".to_string())?;
        let scripted = self
            .live_agent()
            .is_some_and(|a| split_spec(a.backend().name()).0 == "fake");
        if scripted && !self.scripted_ok(&mode) {
            return Err(format!("denied: {}", Failure::DryRunOnly.message()));
        }
        if held {
            // The last frame may be stale: nothing acts on it.
            return Err(self.held_message());
        }
        self.fresh(false).await?;
        let engine = self.direct_engine().map_err(|f| format!("error: {}", f.message()))?;
        self.st.borrow_mut().running = Some(engine.clone());
        // Also when cancelled: the client drops pending commands and releases
        // held input on Listening.
        let _done = Ran(self);
        engine.run_lines(lines, true).await.map_err(|e| format!("error: {e}"))
    }
}

struct Ran<'a>(&'a Session);

impl Drop for Ran<'_> {
    fn drop(&mut self) {
        let closing = {
            let mut st = self.0.st.borrow_mut();
            st.running = None;
            st.closing
        };
        if !closing {
            self.0.label("Listening");
        }
    }
}

struct Turn(Rc<Session>);

impl TurnHeld for Turn {}

impl Drop for Turn {
    fn drop(&mut self) {
        self.0.st.borrow_mut().live.acting = false;
    }
}

struct LiveHost {
    s: Rc<Session>,
    /// Which start this Live is.
    start: u64,
}

impl Host for LiveHost {
    fn now(&self) -> f64 {
        self.s.clock.now()
    }

    fn ring(&self) -> &FrameRing {
        &self.s.ring
    }

    fn held(&self, frame: Option<&Frame>) -> bool {
        self.s.frame_hold(frame).is_some()
    }

    fn windows(&self) -> bool {
        self.s.platform() == freefall_gate::Platform::Windows
    }

    fn is_stop(&self, text: &str) -> bool {
        utterance::is_stop(text)
    }

    fn emit(&self, kind: &str, data: Value) {
        self.s.emit(kind, data);
    }

    fn voice(&self, pcm: Vec<u8>) {
        if !pcm.is_empty() {
            let seq = self.s.next_media();
            self.s.send(Message::media(3, self.s.clock.now(), seq, Arc::from(pcm)));
        }
    }

    fn ax_query(&self) -> BoxFuture<'_, Option<Vec<Value>>> {
        Box::pin(async {
            if !self.s.st.borrow().capabilities.contains("ax.query") {
                return None;
            }
            let key = format!("ax_{}", Session::confirm_id());
            let mut reply = self
                .s
                .request(&key, "ax.query", AX_TIMEOUT, json!({"query_id": key}))
                .await?;
            let elements = match reply.get_mut("elements").map(Value::take) {
                Some(Value::Array(elements)) => elements.into_iter().filter(Value::is_object).collect(),
                _ => vec![],
            };
            Some(elements)
        })
    }

    fn turn(&self) -> Option<Box<dyn TurnHeld>> {
        if self.s.turn_busy() {
            return None;
        }
        self.s.st.borrow_mut().live.acting = true;
        Some(Box::new(Turn(self.s.clone())))
    }

    fn act<'a>(&'a self, lines: &'a [String]) -> BoxFuture<'a, Vec<String>> {
        Box::pin(async {
            if !self.s.st.borrow().live.acting {
                return vec![BUSY.into()];
            }
            self.s.live_lines(lines).await.unwrap_or_else(|why| vec![why])
        })
    }

    fn stop(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.s.stop(true))
    }

    fn lost(&self, reason: &'static str) {
        let (s, start) = (self.s.clone(), self.start);
        tokio::task::spawn_local(async move {
            if s.st.borrow().live.starts == start {
                s.live_stop(true, Some(reason)).await;
            }
        });
    }

    fn delegate(&self, text: &str) -> Result<Delegated, String> {
        let s = &self.s;
        // The live model wrote this text: never a user task.
        s.start(text, false).map_err(|f| f.message())?;
        let (id, listed) = {
            let st = s.st.borrow();
            let listed: Option<Vec<i64>> = st.list.as_ref().map(|l| l.entries.iter().map(|e| e.0).collect());
            (st.current.ok_or("the task did not start")?, listed)
        };
        let state = s.describe(id).map_or(Value::Null, |d| d["state"].clone());
        let mut reply = json!({"ok": true, "task_id": id, "state": state,
                               "note": "the planner is working; you will get a note when it ends"});
        if let Some(listed) = &listed {
            reply["list"] = json!(listed);
        }
        let s = s.clone();
        let done = Box::pin(async move {
            let mut done = s.done.subscribe();
            while s.planning_busy() {
                if done.changed().await.is_err() {
                    break;
                }
            }
            let note = |id: i64| {
                let state = s.describe(id).map_or(Value::Null, |d| d["state"].clone());
                let last = s.tasks.notes(Some(id)).pop().unwrap_or_default();
                (state.as_str().unwrap_or("").to_string(), last)
            };
            match listed {
                None => {
                    let (state, last) = note(id);
                    format!("[Freefall note] Delegated task #{id} ended ({state}): {last}")
                }
                Some(ids) => {
                    let parts: Vec<String> = ids
                        .into_iter()
                        .map(|id| match note(id) {
                            (state, last) if last.is_empty() => format!("#{id} {state}"),
                            (state, last) => format!("#{id} {state}: {last}"),
                        })
                        .collect();
                    format!("[Freefall note] Delegated task list ended. {}", parts.join("; "))
                }
            }
        });
        Ok(Delegated { reply, done })
    }

    fn add_task(&self, text: &str) -> i64 {
        let id = self.s.tasks.add(text, false).id;
        self.s.publish_tasks();
        id
    }

    fn tasks(&self) -> Vec<Value> {
        let all = self.s.tasks.list();
        let recent = &all[all.len().saturating_sub(8)..];
        recent.iter().filter_map(|t| self.s.describe(t.id)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_picks_only_configured_or_local_providers() {
        let mut providers = Providers::default();
        providers.live_provider = "openai-realtime:gpt-realtime-2.1".into();
        assert!(allowed("openai-realtime:gpt-realtime-2.1", &providers).is_ok());
        assert!(allowed("fake:fixture", &providers).is_ok());
        assert!(allowed("openai-realtime:other", &providers).is_err());
        assert!(allowed("gemini-live:gemini-live-1", &providers).is_err());
        providers.allowed_providers = vec!["gemini-live".into()];
        assert!(allowed("gemini-live:gemini-live-1", &providers).is_ok());
        assert!(voice_stays_local("parakeet:v3") && voice_stays_local("whisper-local") && !voice_stays_local("off"));
    }
}
