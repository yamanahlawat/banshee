use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use banshee_common::error::BansheeError;
use reqwest::Client;
use tokio::sync::Notify;

use crate::config::{RemoteTtsConfig, SpeechFormat, TTSConfig};
use crate::credentials::{self, RemoteKey};
use crate::text_to_speech::output::{Chunk, Output};
use crate::text_to_speech::remote::arrival::{Arrival, declared};
use crate::text_to_speech::{ActiveUtterance, Fault, Faults, TtsBackend, lock};

// The bound applies to the wait for headers and to each read. The test bound
// is short, because a fifteen-second test is a test nobody runs, and the
// fixture divides it for the pause it leaves between two chunks.
/// Unmeasured. A ceiling on a server that has stopped answering.
const READ_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_secs(15)
};
/// Unmeasured. Small enough that audio reaches the speaker before the whole
/// body has arrived.
const READ_SIZE: usize = 8 * 1024;
/// Long enough for a server that says what to do about the refusal: the
/// longest message met so far is 188 characters. Short enough for the status
/// line and the Voice panel to stay readable.
const MESSAGE_LIMIT: usize = 240;
/// How far back the search for a word end may reach: the last quarter of what
/// the cap kept. A space further back than that is no word end near the cut,
/// and a cut there would answer a couple of characters in place of a message.
const CUT_WINDOW: usize = 4;

const ONE_REMOTE_VOICE: &str =
    "the remote speaker speaks in tts.remote.voice and takes no voice per reply";

/// One OpenAI-compatible speech server. Each request runs on a runtime of its
/// own on the thread that plays the reply, so a stop can drop it mid-send. It
/// holds the key file's path and never the key.
pub struct RemoteSpeechBackend {
    client: Client,
    base_url: String,
    host: String,
    model: String,
    voice: String,
    instructions: Option<String>,
    response_format: SpeechFormat,
    sample_rate: Option<std::num::NonZero<u32>>,
    credentials: PathBuf,
    output: Arc<Output>,
    fallback: Option<Arc<dyn TtsBackend>>,
    faults: Faults,
}

fn first_audio(host: &str, waited: Duration, chunk: &Chunk) -> String {
    format!(
        "First audio from {host} in {:.2}s, {} Hz, {} channels",
        waited.as_secs_f32(),
        chunk.rate,
        chunk.channels
    )
}

/// The reason a refused answer leaves. The server's own words win, because a
/// status code says nothing a person can act on. `said` is the redacted body,
/// or nothing for a body that was never read.
fn describe_refusal(
    host: &str,
    status: reqwest::StatusCode,
    said: Option<&str>,
    api_key: &str,
) -> String {
    match said.and_then(|body| server_message(body, api_key)) {
        Some(message) => format!("{host} says {message}"),
        None => crate::remote::describe_status(RemoteKey::Tts, status),
    }
}

/// The server's own words, from the shapes an OpenAI-compatible server refuses
/// in. The first shape that carries a non-empty string wins. Redaction runs
/// again here, because a key written as a JSON escape is not in the raw body
/// the first pass read.
fn server_message(body: &str, api_key: &str) -> Option<String> {
    let answer: serde_json::Value = serde_json::from_str(body).ok()?;
    let said = [
        "/error/message",
        "/error",
        "/detail/error",
        "/detail",
        "/message",
    ]
    .into_iter()
    .filter_map(|shape| answer.pointer(shape))
    .find_map(|value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|said| !said.is_empty())
    })?;
    Some(shortened(&credentials::redacted(said, api_key)))
}

/// A message the status line and the Voice panel can hold, on one line.
fn shortened(message: &str) -> String {
    let said = credentials::one_line(message);
    if said.chars().count() <= MESSAGE_LIMIT {
        return said;
    }
    let kept: String = said.chars().take(MESSAGE_LIMIT - 1).collect();
    let cut = kept
        .char_indices()
        .rev()
        .take(kept.chars().count() / CUT_WINDOW)
        .find(|(_, character)| *character == ' ')
        .map_or(kept.len(), |(at, _)| at);
    format!("{}…", &kept[..cut])
}

impl RemoteSpeechBackend {
    pub fn new(
        remote: &RemoteTtsConfig,
        credentials: PathBuf,
        fallback: Option<Arc<dyn TtsBackend>>,
        output: Arc<Output>,
        faults: Faults,
    ) -> Result<Self, BansheeError> {
        if remote.voice.is_empty() {
            return Err(BansheeError::Other(
                "the remote speaker has no voice; name one with: banshee config set tts.remote.voice"
                    .to_string(),
            ));
        }
        let base_url = remote.base_url.trim_end_matches('/').to_string();
        Ok(Self {
            // Bounds the wait for the headers and each read after them, since
            // a long answer may take longer than any bound on the whole
            client: crate::remote::async_builder(RemoteKey::Tts, &remote.base_url)?
                .read_timeout(READ_TIMEOUT)
                .build()
                .map_err(|error| BansheeError::Other(error.to_string()))?,
            host: crate::config::host_of(&base_url),
            base_url,
            model: remote.model.clone(),
            voice: remote.voice.clone(),
            instructions: (!remote.instructions.is_empty()).then(|| remote.instructions.clone()),
            response_format: remote.response_format,
            sample_rate: remote.sample_rate,
            credentials,
            output,
            fallback,
            faults,
        })
    }

    fn body(&self, text: &str) -> serde_json::Value {
        let mut body = serde_json::json!({
            "model": self.model,
            "input": text,
            "voice": self.voice,
            "response_format": self.response_format,
        });
        if let Some(instructions) = &self.instructions {
            body["instructions"] = instructions.clone().into();
        }
        // Neither field goes with WAV: its header states the rate, Groq refuses
        // `stream_format`, and audio.cpp refuses a streamed WAV
        if self.response_format == SpeechFormat::Pcm {
            body["stream_format"] = "audio".into();
            // Sent only when the user named one: a server that takes no such
            // field may refuse the whole request over it
            if let Some(rate) = self.sample_rate {
                body["sample_rate"] = rate.get().into();
            }
        }
        body
    }

    /// The key on file, read for one request.
    fn key(&self) -> Result<String, String> {
        credentials::Credentials::key_at(&self.credentials, RemoteKey::Tts)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| RemoteKey::Tts.no_key())
    }

    /// Sends the request and hands back the answer to read, or the reason it
    /// failed before a single byte of audio. `None` when a stop lands before
    /// the answer: `stopped` reads true, or `stop` is notified.
    fn open(
        &self,
        text: &str,
        stopped: impl Fn() -> bool,
        stop: &Notify,
    ) -> Result<Option<Reading>, String> {
        let api_key = self.key()?;
        if stopped() {
            return Ok(None);
        }
        let runtime = crate::remote::request_runtime().map_err(|error| error.to_string())?;
        let request = self
            .client
            .post(format!("{}/audio/speech", self.base_url))
            .bearer_auth(&api_key)
            .json(&self.body(text));
        // A stop drops the request, which closes the connection, so the rest
        // of the text never leaves. What the system already holds to send
        // still goes.
        let Some(sent) = crate::remote::run_until_stopped(&runtime, stop, || request.send()) else {
            return Ok(None);
        };
        let response =
            sent.map_err(|error| credentials::describe_send_error(&self.host, &error))?;
        let status = response.status();
        if !status.is_success() {
            // A refused key is the one body nothing reads: it is the likeliest
            // place for a server to echo the key back, and the sentence the
            // status carries is already the whole fault
            let said = credentials::may_read_body(status)
                .then(|| runtime.block_on(credentials::read_body(response)));
            log::warn!(
                "{}",
                crate::remote::log_line(RemoteKey::Tts, status, said.as_deref(), &api_key)
            );
            return Err(describe_refusal(
                &self.host,
                status,
                said.as_deref(),
                &api_key,
            ));
        }
        let format = declared(
            response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            self.response_format,
        )?;
        Ok(Some(Reading {
            body: response,
            arrived: bytes::Bytes::new(),
            arrival: Arrival::new(format, self.sample_rate),
            runtime,
        }))
    }
}

enum Report {
    Line(String),
    Fault(Fault),
}

/// The response being read, and what turns its bytes into samples. The body
/// drops before the runtime that reads it.
struct Reading {
    body: reqwest::Response,
    /// What is left of the last piece the server sent.
    arrived: bytes::Bytes,
    arrival: Arrival,
    runtime: tokio::runtime::Runtime,
}

impl Reading {
    /// Fills `buffer` from the answer: `Ok(0)` at its end, and `None` once
    /// `stop` is notified.
    fn read(&mut self, buffer: &mut [u8], stop: &Notify) -> Option<Result<usize, reqwest::Error>> {
        while self.arrived.is_empty() {
            let next = crate::remote::run_until_stopped(&self.runtime, stop, || self.body.chunk())?;
            match next {
                Ok(Some(piece)) => self.arrived = piece,
                Ok(None) => return Some(Ok(0)),
                Err(error) => return Some(Err(error)),
            }
        }
        let read = buffer.len().min(self.arrived.len());
        buffer[..read].copy_from_slice(&self.arrived.split_to(read));
        Some(Ok(read))
    }
}

impl TtsBackend for RemoteSpeechBackend {
    /// Hands `tts.voice` to the local fallback and answers the voice replies
    /// speak in. A `[tts.remote]` change builds another speaker, so this
    /// voice does not move here.
    fn reconfigure(&self, tts: &TTSConfig) -> Option<String> {
        match &self.fallback {
            Some(fallback) => fallback.reconfigure(tts).map(|_| self.voice.clone()),
            None => Some(self.voice.clone()),
        }
    }

    /// The server holds no voice here, so only the fallback has one to free.
    fn unload(&self) -> Option<Arc<dyn TtsBackend>> {
        self.fallback.as_ref()?.unload()
    }

    fn start(
        &self,
        text: &str,
        voice: Option<&str>,
    ) -> Result<Box<dyn ActiveUtterance>, BansheeError> {
        if voice.is_some() {
            return Err(BansheeError::Rejected(ONE_REMOTE_VOICE.into()));
        }
        Ok(Box::new(self.speak(text)?))
    }
}

impl RemoteSpeechBackend {
    /// The utterance unboxed: `start` boxes it for the trait.
    fn speak(&self, text: &str) -> Result<RemoteUtterance, BansheeError> {
        let handover: Arc<Mutex<Handover>> = Arc::default();
        let worker_handover = Arc::clone(&handover);
        let stop = Arc::new(Notify::new());
        let worker_stop = Arc::clone(&stop);
        let fallback = self.fallback.clone();
        let faults = self.faults.clone();
        let text = text.to_string();
        // Cloned rather than borrowed: the chunk iterator outlives this call
        let opener = self.clone_for_worker();

        let mut reading: Option<Reading> = None;
        let mut played = false;
        let mut buffer = [0u8; READ_SIZE];
        // The two numbers the proof records: how long the first words waited,
        // and how long the whole reply took.
        let started = std::time::Instant::now();
        let chunks = std::iter::from_fn(move || {
            // The worker outlives a stop, and its line names a sentence nobody
            // hears.
            let report = |handover: &Handover, said: Report| {
                if handover.stopped {
                    return;
                }
                match said {
                    Report::Line(line) => log::info!("{line}"),
                    Report::Fault(fault) => faults.send(fault),
                }
            };
            // Every failure before the first sample: say why, and let the
            // fallback speak the sentence nobody has heard yet.
            let unheard = |reason: String| {
                if lock(&worker_handover).stopped {
                    return;
                }
                // Outside the lock a stop takes, because a fallback may load a
                // model to start. A stop that lands meanwhile is seen below.
                let started = fallback
                    .as_ref()
                    .map(|fallback| fallback.start_unlocked(&text, None));
                let mut handover = lock(&worker_handover);
                if handover.stopped {
                    if let Some(Ok(mut utterance)) = started {
                        utterance.stop();
                    }
                    return;
                }
                let fault = match started {
                    Some(Ok(utterance)) => {
                        handover.speaking = Some(utterance);
                        Fault::SpokenByFallback(reason)
                    }
                    Some(Err(error)) => Fault::Failed(format!(
                        "{reason}, and the fallback voice did not start: {error}"
                    )),
                    None => Fault::Failed(reason),
                };
                report(&handover, Report::Fault(fault));
            };
            loop {
                let source = match &mut reading {
                    Some(source) => source,
                    None => {
                        match opener.open(&text, || lock(&worker_handover).stopped, &worker_stop) {
                            Ok(Some(source)) => reading.insert(source),
                            Ok(None) => return None,
                            Err(reason) => {
                                unheard(reason);
                                return None;
                            }
                        }
                    }
                };
                let read = match source.read(&mut buffer, &worker_stop) {
                    None => return None,
                    Some(Ok(0)) => {
                        match source.arrival.ended() {
                            // A WAV header with no samples behind it still ends Ok
                            Ok(()) if !played => {
                                unheard(format!("{} sent no audio", opener.host));
                            }
                            Ok(()) => report(
                                &lock(&worker_handover),
                                Report::Line(format!(
                                    "Spoke through {} in {:.2}s",
                                    opener.host,
                                    started.elapsed().as_secs_f32()
                                )),
                            ),
                            Err(reason) => unheard(reason),
                        }
                        return None;
                    }
                    Some(Ok(read)) => read,
                    Some(Err(error)) => {
                        let reason = format!("{} stopped answering: {error}", opener.host);
                        // Words already heard are not spoken again in another
                        // voice, so only a silent failure reaches the fallback
                        if played {
                            report(
                                &lock(&worker_handover),
                                Report::Fault(Fault::Failed(reason)),
                            );
                        } else {
                            unheard(reason);
                        }
                        return None;
                    }
                };
                // A refusal can only land before the first sample: only a WAV
                // header is ever refused
                let chunk = match source.arrival.feed(&buffer[..read]) {
                    Ok(None) => continue,
                    Ok(Some(chunk)) => chunk,
                    Err(reason) => {
                        unheard(reason);
                        return None;
                    }
                };
                if !played {
                    played = true;
                    let handover = lock(&worker_handover);
                    report(
                        &handover,
                        Report::Line(first_audio(&opener.host, started.elapsed(), &chunk)),
                    );
                    report(&handover, Report::Fault(Fault::Played));
                }
                return Some(chunk);
            }
        });

        Ok(RemoteUtterance {
            player: self.output.play(chunks, self.faults.clone())?,
            handover,
            stop,
        })
    }

    /// Everything the worker needs to send the request, without the fallback it
    /// must not touch.
    fn clone_for_worker(&self) -> Self {
        Self {
            client: self.client.clone(),
            base_url: self.base_url.clone(),
            host: self.host.clone(),
            model: self.model.clone(),
            voice: self.voice.clone(),
            instructions: self.instructions.clone(),
            response_format: self.response_format,
            sample_rate: self.sample_rate,
            credentials: self.credentials.clone(),
            output: Arc::clone(&self.output),
            fallback: None,
            faults: self.faults.clone(),
        }
    }
}

/// What the worker may hand the utterance to, and whether a stop got there
/// first. One lock over both: a stop that lands between the two would leave the
/// fallback voice speaking a cancelled sentence, with nothing holding it.
#[derive(Default)]
struct Handover {
    stopped: bool,
    /// The fallback voice speaking instead, when the request failed before a byte.
    speaking: Option<Box<dyn ActiveUtterance>>,
}

struct RemoteUtterance {
    player: crate::text_to_speech::output::PlayerUtterance,
    handover: Arc<Mutex<Handover>>,
    /// Wakes the request or the read the reply's thread is waiting on.
    stop: Arc<Notify>,
}

#[cfg(test)]
impl RemoteUtterance {
    fn queued(&self) -> usize {
        self.player.queued()
    }

    /// Every chunk that reached the player, with the shape it carried.
    fn heard(&self) -> Vec<crate::text_to_speech::output::Chunk> {
        self.player.heard()
    }

    /// The whole reply has been read.
    fn spoken(&self) -> bool {
        // A test cannot wait for `is_finished` here, because a silent output
        // never pulls the chunk it was handed
        self.player.worker_finished()
    }
}

impl ActiveUtterance for RemoteUtterance {
    fn is_finished(&mut self) -> bool {
        self.player.is_finished()
            && lock(&self.handover)
                .speaking
                .as_mut()
                .is_none_or(|utterance| utterance.is_finished())
    }

    fn stop(&mut self) {
        self.player.stop();
        self.stop.notify_one();
        let mut handover = lock(&self.handover);
        handover.stopped = true;
        if let Some(utterance) = handover.speaking.as_mut() {
            utterance.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{READ_TIMEOUT, RemoteSpeechBackend, lock};
    use crate::config::{RemoteTtsConfig, SpeechFormat};
    use crate::test_support::{
        Asked, Listening, companion_models, companion_models_with, ignored_faults, on_demand,
        read_request,
    };
    use crate::text_to_speech::output::Output;
    use crate::text_to_speech::{ActiveUtterance, Fault, Faults, TtsBackend};
    use banshee_common::COMPANION_VOICE;
    use banshee_common::error::BansheeError;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// The pause the fixture leaves between two chunks. A fifth of the read
    /// bound, so a raised gap or a lowered bound cannot make the client read a
    /// pause as a server that stopped answering.
    const GAP: Duration = READ_TIMEOUT.checked_div(5).unwrap();

    /// Answers one HTTP request with `status`, then writes each piece of the
    /// body as its own chunk, `GAP` apart, and returns the raw request it read.
    /// Loopback only: nothing leaves this machine in a test.
    fn serve_speech(
        status: &'static str,
        pieces: Vec<Vec<u8>>,
        close_early: bool,
    ) -> (String, std::thread::JoinHandle<String>) {
        serve_typed(status, "audio/pcm", pieces, close_early)
    }

    fn serve_typed(
        status: &'static str,
        content_type: &'static str,
        pieces: Vec<Vec<u8>>,
        close_early: bool,
    ) -> (String, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = crate::test_support::read_request(&mut stream);
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\n\r\n"
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.flush().unwrap();
            for (at, piece) in pieces.iter().enumerate() {
                if at > 0 {
                    std::thread::sleep(GAP);
                }
                let chunk = [format!("{:x}\r\n", piece.len()).as_bytes(), piece, b"\r\n"].concat();
                // A stopped utterance drops the connection, so a write that
                // fails here is the client leaving, not a fault
                if stream
                    .write_all(&chunk)
                    .and_then(|()| stream.flush())
                    .is_err()
                {
                    break;
                }
            }
            // A body that ends with no terminating chunk is a stream that died
            // mid-utterance, which is the one case no fallback may take over
            if !close_early {
                let _ = stream.write_all(b"0\r\n\r\n").and_then(|()| stream.flush());
            }
            request
        });
        (base_url, handle)
    }

    /// A fallback whose sentence ends when the test says so, and what it was
    /// asked to say. `Listening` finishes at once, which states no ordering.
    #[derive(Default)]
    struct HoldingFallback {
        said: Arc<Mutex<Vec<String>>>,
        ended: Arc<std::sync::atomic::AtomicBool>,
    }

    struct Held(Arc<std::sync::atomic::AtomicBool>);

    impl ActiveUtterance for Held {
        fn is_finished(&mut self) -> bool {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn stop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl TtsBackend for HoldingFallback {
        fn start(
            &self,
            text: &str,
            _voice: Option<&str>,
        ) -> Result<Box<dyn ActiveUtterance>, BansheeError> {
            lock(&self.said).push(text.to_string());
            Ok(Box::new(Held(Arc::clone(&self.ended))))
        }
    }

    fn table(base_url: String, instructions: &str) -> RemoteTtsConfig {
        RemoteTtsConfig {
            base_url,
            model: "gpt-4o-mini-tts".to_string(),
            voice: "marin".to_string(),
            instructions: instructions.to_string(),
            // The fixture writes bare samples, so the tests that read them ask
            // for the format that says they are bare
            response_format: SpeechFormat::Pcm,
            sample_rate: None,
        }
    }

    struct Built {
        backend: RemoteSpeechBackend,
        faults: std::sync::mpsc::Receiver<Fault>,
        fallback_said: Asked,
        /// How many devices the output behind the backend has opened.
        opened: Arc<std::sync::atomic::AtomicU64>,
    }

    fn built(base_url: String, instructions: &str, with_fallback: bool) -> Built {
        build(table(base_url, instructions), with_fallback)
    }

    fn build(remote: RemoteTtsConfig, with_fallback: bool) -> Built {
        keyed(remote, with_fallback, "sk-test")
    }

    fn keyed(remote: RemoteTtsConfig, with_fallback: bool, api_key: &str) -> Built {
        let fallback_said = Asked::default();
        let fallback: Option<Arc<dyn TtsBackend>> = with_fallback
            .then(|| Arc::new(Listening(Arc::clone(&fallback_said))) as Arc<dyn TtsBackend>);
        let (output, opened) = Output::counting();
        let (backend, faults) = assembled(&remote, api_key, fallback, output);
        Built {
            backend,
            faults,
            fallback_said,
            opened,
        }
    }

    /// The backend and its fault channel, on whichever fallback and output the
    /// test hands it. A test that watches an utterance end needs an output that
    /// drains, and one that watches the ordering needs a fallback it can hold.
    fn assembled(
        remote: &RemoteTtsConfig,
        api_key: &str,
        fallback: Option<Arc<dyn TtsBackend>>,
        output: Output,
    ) -> (RemoteSpeechBackend, std::sync::mpsc::Receiver<Fault>) {
        let (backend, faults) = speaker(remote, api_key, fallback, output);
        (backend.unwrap(), faults)
    }

    fn speaker(
        remote: &RemoteTtsConfig,
        api_key: &str,
        fallback: Option<Arc<dyn TtsBackend>>,
        output: Output,
    ) -> (
        Result<RemoteSpeechBackend, BansheeError>,
        std::sync::mpsc::Receiver<Fault>,
    ) {
        let (sender, faults) = std::sync::mpsc::channel();
        let backend = RemoteSpeechBackend::new(
            remote,
            crate::test_support::key_file_holding(crate::credentials::RemoteKey::Tts, api_key),
            fallback,
            Arc::new(output),
            Faults::new(sender),
        );
        (backend, faults)
    }

    #[test]
    fn a_reply_with_no_key_on_file_sends_nothing_and_names_the_key() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let remote = table(format!("http://{}/v1", server.local_addr().unwrap()), "");
        let (sender, faults) = std::sync::mpsc::channel();
        let keys =
            crate::test_support::key_file_holding(crate::credentials::RemoteKey::Tts, "sk-test");
        let backend = RemoteSpeechBackend::new(
            &remote,
            keys.clone(),
            None,
            Arc::new(Output::silent()),
            Faults::new(sender),
        )
        .unwrap();
        crate::test_support::write_key(&keys, crate::credentials::RemoteKey::Tts, "");

        let _utterance = backend.start("Hello.", None).unwrap();
        let reason = failure(&faults);
        assert!(reason.contains("tts.remote.api_key"), "{reason}");
        server.set_nonblocking(true).unwrap();
        assert!(server.accept().is_err(), "nothing connected to the server");
    }

    #[test]
    fn plain_http_to_the_internet_builds_no_speaker() {
        let (output, _opened) = Output::counting();
        let remote = table("http://api.example.com/v1".to_string(), "");
        let (Err(error), _faults) = speaker(&remote, "sk-test", None, output) else {
            panic!("plain http to the internet must build no speaker");
        };
        assert!(
            error
                .to_string()
                .contains("tts.remote.base_url needs https for api.example.com"),
            "{error}"
        );
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(
                std::time::Instant::now() < deadline,
                "{what} did not happen within 5s"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn pcm(values: &[i16]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    fn failure(faults: &std::sync::mpsc::Receiver<Fault>) -> String {
        match next_fault(faults) {
            Fault::Failed(reason) => reason,
            other => panic!("this utterance must have failed unheard: {other:?}"),
        }
    }

    fn spoken_by_fallback(faults: &std::sync::mpsc::Receiver<Fault>) -> String {
        match next_fault(faults) {
            Fault::SpokenByFallback(reason) => reason,
            other => panic!("the fallback must have spoken this utterance: {other:?}"),
        }
    }

    fn next_fault(faults: &std::sync::mpsc::Receiver<Fault>) -> Fault {
        faults
            .recv_timeout(Duration::from_secs(5))
            .expect("no fault arrived within 5s")
    }

    // The remote speaker plays through the same output as everything else, and
    // the reply's own thread moves it. Nothing here has to remember to look.
    #[test]
    fn a_remote_reply_follows_the_device_like_any_other() {
        let (base_url, served) = serve_speech("200 OK", vec![pcm(&[0, 1, 2, 3, 4, 5])], false);
        let built = built(base_url, "", false);
        let utterance = built
            .backend
            .speak("One sentence.")
            .expect("a test device opens");
        wait_until("the reply is read", || utterance.spoken());

        let deadline = std::time::Instant::now() + crate::text_to_speech::output::dead_output() * 4;
        while built.opened.load(std::sync::atomic::Ordering::Relaxed) < 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "a reply nothing plays never moved to another device"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = served.join();
    }

    #[test]
    fn an_utterance_posts_the_whole_text_the_model_the_voice_and_the_instructions() {
        let (base_url, served) = serve_speech("200 OK", vec![pcm(&[0, 1, 2, 3, 4, 5])], false);
        let built = built(base_url, "Calm and even", false);
        let utterance = built
            .backend
            .speak("One sentence. And a second.")
            .expect("a test device opens");
        wait_until("the reply is read", || utterance.spoken());

        let request = served.join().unwrap();
        assert!(
            request.starts_with("POST /v1/audio/speech HTTP/1.1"),
            "{request}"
        );
        assert!(
            request.contains("authorization: Bearer sk-test")
                || request.contains("Authorization: Bearer sk-test")
        );
        let body = request.split("\r\n\r\n").nth(1).expect("a JSON body");
        let sent: serde_json::Value = serde_json::from_str(body).expect("valid JSON");
        // One request per utterance: a per-sentence split would break the voice
        assert_eq!(sent["input"], "One sentence. And a second.");
        assert_eq!(sent["model"], "gpt-4o-mini-tts");
        assert_eq!(sent["voice"], "marin");
        assert_eq!(sent["response_format"], "pcm");
        assert_eq!(sent["stream_format"], "audio");
        assert_eq!(sent["instructions"], "Calm and even");
    }

    #[test]
    fn the_request_carries_no_speed() {
        let (base_url, served) = serve_speech("200 OK", vec![pcm(&[0, 1, 2, 3, 4, 5])], false);
        let built = built(base_url, "", false);
        let utterance = built.backend.speak("Hello.").expect("a test device opens");
        wait_until("the reply is read", || utterance.spoken());

        let sent = sent_body(&served.join().unwrap());
        assert!(sent.get("speed").is_none(), "{sent}");
    }

    #[test]
    fn an_empty_instruction_is_left_out() {
        let (base_url, served) = serve_speech("200 OK", vec![pcm(&[0, 1, 2, 3, 4, 5])], false);
        let built = built(base_url, "", false);
        let utterance = built.backend.speak("Hello.").expect("a test device opens");
        wait_until("the reply is read", || utterance.spoken());

        let request = served.join().unwrap();
        let body = request.split("\r\n\r\n").nth(1).expect("a JSON body");
        let sent: serde_json::Value = serde_json::from_str(body).expect("valid JSON");
        assert!(sent.get("instructions").is_none(), "{sent}");
    }

    #[test]
    fn a_voice_this_backend_cannot_apply_is_refused() {
        let built = built("https://unused.invalid/v1".to_string(), "", false);
        let Err(error) = built.backend.start("Hello.", Some("cedar")) else {
            panic!("the remote speaker cannot honour a per-request voice, so it must refuse");
        };
        assert!(matches!(error, BansheeError::Rejected(_)), "{error:?}");
        assert!(error.to_string().contains("tts.remote.voice"), "{error}");
    }

    #[test]
    fn the_first_chunk_reaches_the_player_before_the_second_is_written() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (release, held) = std::sync::mpsc::channel::<()>();
        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request(&mut stream);
            let chunk = |piece: Vec<u8>| {
                [format!("{:x}\r\n", piece.len()).as_bytes(), &piece, b"\r\n"].concat()
            };
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nTransfer-Encoding: chunked\r\n\r\n")
                .unwrap();
            stream.write_all(&chunk(pcm(&[1; 480]))).unwrap();
            stream.flush().unwrap();
            let _ = held.recv();
            let _ = stream
                .write_all(&chunk(pcm(&[2; 480])))
                .and_then(|()| stream.write_all(b"0\r\n\r\n"))
                .and_then(|()| stream.flush());
        });
        let built = built(base_url, "", false);
        let utterance = built
            .backend
            .speak("Two chunks.")
            .expect("a test device opens");

        wait_until("the first chunk is queued", || utterance.queued() >= 1);
        release.send(()).unwrap();
        wait_until("both chunks are queued", || utterance.queued() == 2);
        served.join().unwrap();
    }

    #[test]
    fn a_stop_mid_stream_ends_the_utterance() {
        let (base_url, served) = serve_speech(
            "200 OK",
            vec![pcm(&[1; 480]), pcm(&[2; 480]), pcm(&[3; 480])],
            false,
        );
        let built = built(base_url, "", false);
        let mut utterance = built
            .backend
            .speak("Three chunks.")
            .expect("a test device opens");
        wait_until("the first chunk is queued", || utterance.queued() >= 1);
        utterance.stop();
        wait_until("the utterance ends", || utterance.spoken());
        assert_eq!(utterance.queued(), 1, "no chunk may follow a stop");
        let _ = served.join();
    }

    // A fallback started after the stop would speak over the stopped sentence,
    // and no stop could reach it.
    #[test]
    fn a_stop_before_the_first_byte_starts_no_fallback() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (asked, request_read) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel();
        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request(&mut stream);
            asked.send(()).unwrap();
            let _ = held.recv();
            // The request fails with no answer at all, which is the one case a
            // fallback may take over
            drop(stream);
        });

        let built = built(base_url, "", true);
        let mut utterance = built
            .backend
            .speak("Cancel this.")
            .expect("a test device opens");
        request_read
            .recv_timeout(Duration::from_secs(5))
            .expect("the request reached the server");
        utterance.stop();
        release.send(()).unwrap();

        wait_until("the request ends", || utterance.spoken());
        assert!(
            built.fallback_said.lock().unwrap().is_empty(),
            "a stopped sentence is not spoken again"
        );
        assert!(
            built.faults.recv_timeout(GAP).is_err(),
            "a stopped sentence reports nothing"
        );
        served.join().unwrap();
    }

    // A played report clears a fault the next sentence sets.
    #[test]
    fn a_stop_before_the_first_byte_sends_no_played_when_the_byte_then_arrives() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (asked, request_read) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel();
        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request(&mut stream);
            asked.send(()).unwrap();
            let _ = held.recv();
            let head =
                "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nTransfer-Encoding: chunked\r\n\r\n";
            let piece = pcm(&[1; 480]);
            let chunk = [format!("{:x}\r\n", piece.len()).as_bytes(), &piece, b"\r\n"].concat();
            // The stop closed the connection, so a write here may fail
            let _ = stream
                .write_all(head.as_bytes())
                .and_then(|()| stream.write_all(&chunk))
                .and_then(|()| stream.write_all(b"0\r\n\r\n"));
        });

        let built = built(base_url, "", false);
        let mut utterance = built
            .backend
            .speak("Cancel before the byte.")
            .expect("a test device opens");
        request_read
            .recv_timeout(Duration::from_secs(5))
            .expect("the request reached the server");
        utterance.stop();
        release.send(()).unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match built.faults.recv_timeout(Duration::from_millis(50)) {
                Ok(Fault::Played) => {
                    panic!("a stopped sentence must not report a played utterance")
                }
                Ok(fault) => {
                    panic!("a stopped sentence must not report a failure: {fault:?}")
                }
                Err(_) if utterance.spoken() => break,
                Err(_) => assert!(
                    std::time::Instant::now() < deadline,
                    "the worker did not end within 5s"
                ),
            }
        }
        served.join().unwrap();
    }

    #[test]
    fn a_fallback_that_does_not_start_is_named_in_the_reason() {
        let (base_url, served) = serve_speech("401 Unauthorized", vec![], false);
        let fallback: Option<Arc<dyn TtsBackend>> = Some(Arc::new(crate::test_support::Refusing));
        let (backend, faults) =
            assembled(&table(base_url, ""), "sk-test", fallback, Output::silent());
        let mut utterance = backend.start("Say this anyway.", None).unwrap();

        assert_eq!(
            failure(&faults),
            "the remote speaker refused the key, and the fallback voice did not start: no voice here"
        );
        wait_until("the utterance ends", || utterance.is_finished());
        assert!(
            faults.recv_timeout(GAP).is_err(),
            "no second fault follows the first"
        );
        let _ = served.join();
    }

    // A server that answers 200 with an audio type and then drops the
    // connection leaves nothing heard, so the whole sentence is still the
    // fallback's to speak.
    #[test]
    fn a_stream_that_dies_before_the_first_byte_hands_the_text_to_the_fallback() {
        let (base_url, served) = serve_speech("200 OK", vec![], true);
        let built = built(base_url, "", true);
        let mut utterance = built.backend.start("Say this anyway.", None).unwrap();
        let reason = spoken_by_fallback(&built.faults);
        assert!(reason.contains("stopped answering"), "{reason}");
        wait_until("the fallback is asked", || {
            !built.fallback_said.lock().unwrap().is_empty()
        });
        assert_eq!(
            built.fallback_said.lock().unwrap().as_slice(),
            [("Say this anyway.".to_string(), None)]
        );
        wait_until("the utterance ends", || utterance.is_finished());
        let _ = served.join();
    }

    // `Output::silent()` is a mixer nobody pulls from, so `is_finished` cannot
    // answer true under it, and every other test here waits on the request
    // instead. The `SpeechPlayer` queue turns on this answer: nothing else
    // starts the next utterance or clears the speaking flag.
    #[test]
    fn a_played_utterance_ends_once_the_device_takes_its_samples() {
        const SAMPLES: usize = 2_400;
        let (base_url, served) = serve_speech("200 OK", vec![pcm(&[1; SAMPLES])], false);
        let (output, mut mixed) = Output::readable();
        let (backend, _faults) = assembled(&table(base_url, ""), "sk-test", None, output);
        let mut utterance = backend
            .speak("Every word of this.")
            .expect("a test device opens");

        wait_until("the samples reach the player", || utterance.queued() > 0);
        assert!(
            !utterance.is_finished(),
            "samples the device has not taken are not spoken yet"
        );

        wait_until("the utterance ends", || {
            // A device pulls the samples; nothing else empties the player.
            mixed.by_ref().take(SAMPLES).for_each(drop);
            utterance.is_finished()
        });
        let _ = served.join();
    }

    // The fallback speaks the sentence the person is waiting for, and the
    // request it replaced ended long before it does. An utterance that answered
    // on the request alone would open the microphone over that sentence.
    #[test]
    fn a_failed_utterance_ends_only_once_its_fallback_ends() {
        let (base_url, served) = serve_speech("401 Unauthorized", vec![], false);
        let fallback = Arc::new(HoldingFallback::default());
        let (backend, faults) = assembled(
            &table(base_url, ""),
            "sk-test",
            Some(Arc::clone(&fallback) as Arc<dyn TtsBackend>),
            // No chunk is ever queued, so this player is empty whatever a
            // device does with it
            Output::silent(),
        );
        let mut utterance = backend
            .speak("Say this anyway.")
            .expect("a test device opens");

        assert_eq!(
            spoken_by_fallback(&faults),
            "the remote speaker refused the key"
        );
        wait_until("the fallback takes the sentence", || {
            !lock(&fallback.said).is_empty()
        });
        wait_until("the request ends", || utterance.spoken());
        assert!(
            !utterance.is_finished(),
            "the fallback is still speaking the sentence"
        );

        fallback
            .ended
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            utterance.is_finished(),
            "the fallback ended, so the utterance has"
        );
        let _ = served.join();
    }

    #[test]
    fn an_unknown_model_or_voice_is_named_as_such() {
        let (base_url, served) = serve_speech("404 Not Found", vec![], false);
        let built = built(base_url, "", false);
        let _utterance = built.backend.start("Hello.", None).unwrap();
        assert_eq!(
            failure(&built.faults),
            "the remote speaker has no such model or voice"
        );
        let _ = served.join();
    }

    #[test]
    fn a_status_with_no_wording_of_its_own_is_reported_by_its_code() {
        let (base_url, served) = serve_speech("503 Service Unavailable", vec![], false);
        let built = built(base_url, "", false);
        let _utterance = built.backend.start("Hello.", None).unwrap();
        assert_eq!(failure(&built.faults), "the remote speaker answered 503");
        let _ = served.join();
    }

    #[test]
    fn a_server_that_is_not_there_names_the_host() {
        let base_url = crate::test_support::UNREACHABLE_BASE_URL.to_string();
        let built = built(base_url, "", false);
        let _utterance = built.backend.start("Hello.", None).unwrap();
        let reason = failure(&built.faults);
        assert!(reason.contains("127.0.0.1"), "{reason}");
        assert!(reason.contains("could not be reached"), "{reason}");
    }

    #[test]
    fn a_server_that_stops_answering_names_the_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let held = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request(&mut stream);
            std::thread::sleep(Duration::from_secs(2));
        });
        let built = built(base_url, "", false);
        let _utterance = built.backend.start("Hello.", None).unwrap();
        let reason = failure(&built.faults);
        assert!(reason.contains("did not answer in time"), "{reason}");
        let _ = held.join();
    }

    // An utterance already half heard must not be spoken again from the start
    // in another voice.
    #[test]
    fn no_fallback_takes_over_after_the_first_chunk() {
        let (base_url, served) = serve_speech("200 OK", vec![pcm(&[1; 480])], true);
        let built = built(base_url, "", true);
        let utterance = built
            .backend
            .speak("Half of this.")
            .expect("a test device opens");
        wait_until("the first chunk is queued", || utterance.queued() >= 1);
        let played = built.faults.recv_timeout(Duration::from_secs(5));
        assert!(
            matches!(&played, Ok(Fault::Played)),
            "the first chunk was heard: {played:?}"
        );
        let reason = failure(&built.faults);
        assert!(!reason.is_empty(), "the reason is still written down");
        assert!(
            built.fallback_said.lock().unwrap().is_empty(),
            "no fallback may take over mid-utterance"
        );
        let _ = served.join();
    }

    // The first chunk that plays clears the reason the utterance before it left.
    #[test]
    fn an_utterance_that_plays_reports_that_it_played() {
        let (base_url, served) = serve_speech("200 OK", vec![pcm(&[1; 480])], false);
        let built = built(base_url, "", false);
        let utterance = built.backend.speak("Hello.").expect("a test device opens");
        wait_until("the reply is read", || utterance.spoken());
        let played = built.faults.try_recv();
        assert!(
            matches!(&played, Ok(Fault::Played)),
            "a chunk that played must say so: {played:?}"
        );
        served.join().unwrap();
    }

    // The local voice reports its own first sample on the channel the remote
    // speaker shares, a moment after the remote speaker said why it failed.
    #[test]
    fn the_reason_the_fallback_spoke_survives_the_fallback_playing() {
        let (base_url, served) = serve_speech("401 Unauthorized", vec![], false);
        let (faults, reports) = std::sync::mpsc::channel();
        let faults = Faults::new(faults);
        let fallback_faults = faults.standing_in();
        let backend = RemoteSpeechBackend::new(
            &table(base_url, ""),
            crate::test_support::key_file_holding(crate::credentials::RemoteKey::Tts, "sk-test"),
            Some(Arc::new(Listening(Asked::default())) as Arc<dyn TtsBackend>),
            Arc::new(Output::silent()),
            faults,
        )
        .unwrap();
        let state = crate::test_support::daemon_state(std::sync::mpsc::channel().0);
        let (cues, _heard) = crate::audio::cues::Cues::recording();
        let draining = Arc::clone(&state);
        let drain = std::thread::spawn(move || {
            crate::text_to_speech::drain_faults(draining, cues, reports);
        });

        let mut utterance = backend.start("Say this anyway.", None).unwrap();
        wait_until("the reason is recorded", || {
            state.last_speech_error().is_some()
        });
        fallback_faults.send(Fault::Played);
        wait_until("the utterance ends", || utterance.is_finished());
        drop((utterance, backend, fallback_faults));
        wait_until("every fault is drained", || drain.is_finished());

        assert_eq!(
            state.last_speech_error().as_deref(),
            Some("the remote speaker refused the key")
        );
        let _ = served.join();
    }

    /// A local voice built on first use, counting its builds and naming the
    /// voice each was asked for.
    fn counted_on_demand(said: &Asked, builds: &Arc<Mutex<Vec<String>>>) -> Arc<dyn TtsBackend> {
        let said = Arc::clone(said);
        let builds = Arc::clone(builds);
        Arc::new(on_demand(
            &companion_models_with(&["am_adam"]),
            move |voice: &str| {
                lock(&builds).push(voice.to_string());
                Ok(Box::new(Listening(Arc::clone(&said))) as Box<dyn TtsBackend>)
            },
            ignored_faults(),
        ))
    }

    #[test]
    fn a_failed_reply_is_spoken_by_the_local_voice() {
        let (said, builds) = (Arc::default(), Arc::default());
        let fallback = Some(counted_on_demand(&said, &builds));
        assert!(
            lock(&builds).is_empty(),
            "a remote speaker that works never loads it"
        );

        let (base_url, served) = serve_speech("401 Unauthorized", vec![], false);
        let (backend, faults) =
            assembled(&table(base_url, ""), "sk-test", fallback, Output::silent());
        let mut utterance = backend.start("Say this anyway.", None).unwrap();

        assert_eq!(
            spoken_by_fallback(&faults),
            "the remote speaker refused the key"
        );
        wait_until("the fallback speaks", || !lock(&said).is_empty());
        wait_until("the utterance ends", || utterance.is_finished());
        assert_eq!(
            lock(&said).as_slice(),
            [("Say this anyway.".to_string(), None)]
        );
        assert_eq!(lock(&builds).as_slice(), [COMPANION_VOICE.to_string()]);
        let _ = served.join();
    }

    #[test]
    fn a_voice_write_reaches_the_local_fallback() {
        let (said, builds) = (Arc::default(), Arc::default());
        let built = build_with(counted_on_demand(&said, &builds));
        let tts = crate::config::TTSConfig {
            voice: "am_adam".to_string(),
            ..Default::default()
        };

        assert_eq!(built.0.reconfigure(&tts).as_deref(), Some("marin"));
        built
            .0
            .fallback
            .as_ref()
            .unwrap()
            .start("Hello.", None)
            .unwrap();
        wait_until("the fallback loads", || !lock(&builds).is_empty());
        assert_eq!(lock(&builds).as_slice(), ["am_adam".to_string()]);
    }

    #[test]
    fn the_fallback_voice_is_freed_when_idle_and_read_again_when_next_needed() {
        let (said, builds) = (Arc::default(), Arc::default());
        let built = build_with(counted_on_demand(&said, &builds));
        assert!(
            built.0.unload().is_none(),
            "a server that works loads nothing"
        );
        let fallback = Arc::clone(built.0.fallback.as_ref().unwrap());

        fallback.start("One.", None).unwrap();
        wait_until("the fallback loads", || lock(&builds).len() == 1);
        wait_until("the fallback is kept", || built.0.unload().is_some());
        fallback.start("Two.", None).unwrap();
        wait_until("the fallback loads again", || lock(&builds).len() == 2);
    }

    #[test]
    fn a_fallback_that_will_not_load_is_one_fault_with_both_reasons() {
        let fallback: Arc<dyn TtsBackend> = Arc::new(on_demand(
            &companion_models(),
            |_voice: &str| Err(BansheeError::Other("the model will not load".into())),
            ignored_faults(),
        ));
        let (base_url, served) = serve_speech("401 Unauthorized", vec![], false);
        let (backend, faults) = assembled(
            &table(base_url, ""),
            "sk-test",
            Some(fallback),
            Output::silent(),
        );
        let mut utterance = backend.start("Say this anyway.", None).unwrap();

        let reason = failure(&faults);
        assert!(
            reason.contains("the remote speaker refused the key"),
            "{reason}"
        );
        assert!(reason.contains("the model will not load"), "{reason}");
        wait_until("the utterance ends", || utterance.is_finished());
        assert!(faults.recv_timeout(GAP).is_err(), "one fault, so one cue");
        let _ = served.join();
    }

    /// A fallback whose start waits for the test, as a voice that is loading.
    struct Loading {
        entered: Mutex<std::sync::mpsc::Sender<()>>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
        ended: Arc<std::sync::atomic::AtomicBool>,
    }

    impl TtsBackend for Loading {
        fn start(
            &self,
            _text: &str,
            _voice: Option<&str>,
        ) -> Result<Box<dyn ActiveUtterance>, BansheeError> {
            let _ = lock(&self.entered).send(());
            let _ = lock(&self.release).recv();
            Ok(Box::new(Held(Arc::clone(&self.ended))))
        }
    }

    #[test]
    fn a_stop_while_the_fallback_starts_waits_for_nothing_and_leaves_nothing_playing() {
        let (entered_to, entered) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let ended: Arc<std::sync::atomic::AtomicBool> = Arc::default();
        let fallback: Arc<dyn TtsBackend> = Arc::new(Loading {
            entered: Mutex::new(entered_to),
            release: Mutex::new(released),
            ended: Arc::clone(&ended),
        });
        let (base_url, served) = serve_speech("401 Unauthorized", vec![], false);
        let (backend, _faults) = assembled(
            &table(base_url, ""),
            "sk-test",
            Some(fallback),
            Output::silent(),
        );
        let mut utterance = backend.start("Cancel this.", None).unwrap();
        entered
            .recv_timeout(Duration::from_secs(5))
            .expect("the fallback is starting");

        let (stopped_to, stopped) = std::sync::mpsc::channel();
        let stopper = std::thread::spawn(move || {
            utterance.stop();
            let _ = stopped_to.send(());
            utterance
        });
        let waited = stopped.recv_timeout(Duration::from_secs(1));
        release.send(()).unwrap();
        waited.expect("a stop does not wait for a fallback to start");

        let mut utterance = stopper.join().unwrap();
        wait_until("the fallback is stopped", || {
            ended.load(std::sync::atomic::Ordering::SeqCst)
        });
        wait_until("the utterance ends", || utterance.is_finished());
        let _ = served.join();
    }

    fn build_with(
        fallback: Arc<dyn TtsBackend>,
    ) -> (RemoteSpeechBackend, std::sync::mpsc::Receiver<Fault>) {
        assembled(
            &table("https://unused.invalid/v1".to_string(), ""),
            "sk-test",
            Some(fallback),
            Output::silent(),
        )
    }

    /// A minimal 16-bit mono WAV. The chunk sizes are the ones a server that
    /// streams cannot know, so they are left at zero.
    fn wav(rate: u32, values: &[i16]) -> Vec<u8> {
        let mut out = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data\0\0\0\0");
        out.extend_from_slice(&pcm(values));
        out
    }

    fn sent_body(request: &str) -> serde_json::Value {
        let body = request.split("\r\n\r\n").nth(1).expect("a JSON body");
        serde_json::from_str(body).expect("valid JSON")
    }

    // Groq writes an asked rate into the WAV header without resampling, so the
    // reply plays at the wrong speed, and refuses `stream_format` outright.
    #[test]
    fn a_wav_utterance_names_no_rate_or_stream_even_when_a_rate_is_set() {
        let (base_url, served) =
            serve_typed("200 OK", "audio/wav", vec![wav(24_000, &[16_384])], false);
        let mut remote = table(base_url, "");
        remote.response_format = SpeechFormat::Wav;
        remote.sample_rate = std::num::NonZero::new(44_100);
        let built = build(remote, false);
        let utterance = built.backend.speak("Hello.").expect("a test device opens");
        wait_until("the reply is read", || utterance.spoken());

        let sent = sent_body(&served.join().unwrap());
        assert_eq!(sent["response_format"], "wav");
        assert!(sent.get("sample_rate").is_none(), "{sent}");
        assert!(sent.get("stream_format").is_none(), "{sent}");
    }

    #[test]
    fn a_rate_that_is_set_is_asked_for() {
        let (base_url, served) = serve_speech("200 OK", vec![pcm(&[0, 1, 2, 3, 4, 5])], false);
        let mut remote = table(base_url, "");
        remote.sample_rate = std::num::NonZero::new(22_050);
        let built = build(remote, false);
        let utterance = built.backend.speak("Hello.").expect("a test device opens");
        wait_until("the reply is read", || utterance.spoken());

        let sent = sent_body(&served.join().unwrap());
        assert_eq!(sent["sample_rate"], 22_050);
    }

    #[test]
    fn the_first_audio_line_names_the_rate_and_channels_it_plays_at() {
        let chunk = super::Chunk {
            samples: vec![0.0; 4],
            rate: std::num::NonZero::new(22_050).unwrap(),
            channels: std::num::NonZero::new(2).unwrap(),
        };
        let line = super::first_audio("api.groq.com", Duration::from_millis(1_250), &chunk);
        assert_eq!(
            line,
            "First audio from api.groq.com in 1.25s, 22050 Hz, 2 channels"
        );
    }

    #[test]
    fn a_wav_answer_and_a_bare_answer_play_the_same_audio() {
        let values: Vec<i16> = (0..480).map(|value| value * 60).collect();

        let (wav_url, wav_served) =
            serve_typed("200 OK", "audio/wav", vec![wav(24_000, &values)], false);
        let mut asks_wav = table(wav_url, "");
        asks_wav.response_format = SpeechFormat::Wav;
        let heard_wav = spoken_by(build(asks_wav, false));
        wav_served.join().unwrap();

        let (pcm_url, pcm_served) = serve_speech("200 OK", vec![pcm(&values)], false);
        let heard_pcm = spoken_by(build(table(pcm_url, ""), false));
        pcm_served.join().unwrap();

        assert_eq!(heard_wav, heard_pcm);
        assert_eq!(heard_wav[0].samples.len(), values.len());
        assert_eq!(heard_wav[0].rate.get(), 24_000);
    }

    // tts.ai answers a `pcm` request with a WAV file and declares it.
    #[test]
    fn a_wav_answer_to_a_pcm_request_plays_at_its_own_rate() {
        let (base_url, served) = serve_typed(
            "200 OK",
            "audio/wav",
            vec![wav(22_050, &[16_384, -16_384])],
            false,
        );
        let heard = spoken_by(build(table(base_url, ""), false));
        served.join().unwrap();
        assert_eq!(heard[0].rate.get(), 22_050);
        assert_eq!(heard[0].samples, vec![0.5, -0.5]);
    }

    // audio.cpp streams its samples as application/octet-stream, and -1025 is
    // the bytes `ff fb`, which is also how an MP3 frame opens.
    #[test]
    fn samples_under_a_type_that_names_no_format_play_as_the_pcm_asked_for() {
        let values = [-1_025, 4_096, -4_096, 0];
        let (base_url, served) = serve_typed(
            "200 OK",
            "application/octet-stream",
            vec![pcm(&values)],
            false,
        );
        let heard = spoken_by(build(table(base_url, ""), false));
        served.join().unwrap();
        assert_eq!(heard[0].samples.len(), values.len());
    }

    fn spoken_by(built: Built) -> Vec<crate::text_to_speech::output::Chunk> {
        let utterance = built
            .backend
            .speak("The same sentence.")
            .expect("a test device opens");
        wait_until("the reply is read", || utterance.spoken());
        utterance.heard()
    }

    #[test]
    fn an_answer_that_is_not_audio_is_refused_by_its_type() {
        let (base_url, served) = serve_typed(
            "200 OK",
            "application/json",
            vec![br#"{"error":{"message":"no such voice"}}"#.to_vec()],
            false,
        );
        let built = built(base_url, "", false);
        let _utterance = built.backend.start("Hello.", None).unwrap();
        let reason = failure(&built.faults);
        assert!(reason.contains("application/json"), "{reason}");
        let _ = served.join();
    }

    // A header names the shape of samples that never arrive. Nothing was
    // heard, so the reply is still the fallback's to speak, and the reason
    // clears the failure the utterance before it left standing.
    #[test]
    fn an_answer_of_a_header_and_no_samples_hands_the_text_to_the_fallback() {
        let (base_url, served) = serve_typed("200 OK", "audio/wav", vec![wav(24_000, &[])], false);
        let mut remote = table(base_url, "");
        remote.response_format = SpeechFormat::Wav;
        let built = build(remote, true);
        let mut utterance = built.backend.start("Say this anyway.", None).unwrap();
        let reason = spoken_by_fallback(&built.faults);
        assert!(reason.contains("sent no audio"), "{reason}");
        wait_until("the fallback is asked", || {
            !built.fallback_said.lock().unwrap().is_empty()
        });
        assert_eq!(
            built.fallback_said.lock().unwrap().as_slice(),
            [("Say this anyway.".to_string(), None)]
        );
        wait_until("the utterance ends", || utterance.is_finished());
        let _ = served.join();
    }

    #[test]
    fn an_empty_pcm_answer_is_refused() {
        let (base_url, served) = serve_speech("200 OK", vec![], false);
        let built = built(base_url, "", false);
        let _utterance = built.backend.start("Hello.", None).unwrap();
        let reason = failure(&built.faults);
        assert!(reason.contains("sent no audio"), "{reason}");
        let _ = served.join();
    }

    #[test]
    fn an_answer_with_no_decoder_here_is_named_and_the_fallback_speaks_the_text() {
        let (base_url, served) = serve_typed(
            "200 OK",
            "audio/ogg",
            vec![b"OggS\0\x02\0\0\0\0\0\0\0\0".to_vec()],
            false,
        );
        let built = built(base_url, "", true);
        let _utterance = built.backend.start("Say this anyway.", None).unwrap();
        let reason = spoken_by_fallback(&built.faults);
        assert!(reason.contains("audio/ogg"), "{reason}");
        wait_until("the fallback is asked", || {
            !built.fallback_said.lock().unwrap().is_empty()
        });
        assert_eq!(
            built.fallback_said.lock().unwrap().as_slice(),
            [("Say this anyway.".to_string(), None)]
        );
        let _ = served.join();
    }

    const ACTIONABLE_REFUSAL: &str = r#"{"error":{"message":"The model `canopylabs/orpheus-v1-english` requires terms acceptance. Please have the org admin accept the terms at https://console.groq.com/playground?model=canopylabs%2Forpheus-v1-english","type":"invalid_request_error","code":"model_terms_required"}}"#;

    /// Shaped like a key and issued by nobody.
    const FAKE_KEY: &str = "sk-proj-7Qm4Xb2vR8tL1yWn3cZa";

    /// The reason one refused answer leaves.
    fn refusal(status: &'static str, body: &str, api_key: &str) -> String {
        let (base_url, served) = serve_typed(
            status,
            "application/json",
            vec![body.as_bytes().to_vec()],
            false,
        );
        let built = keyed(table(base_url, ""), false, api_key);
        let _utterance = built.backend.start("Hello.", None).unwrap();
        let reason = failure(&built.faults);
        let _ = served.join();
        reason
    }

    /// The server's own words from one body.
    fn message_of(body: &str) -> Option<String> {
        super::server_message(body, FAKE_KEY)
    }

    #[test]
    fn every_shape_a_server_refuses_in_yields_its_message() {
        for (body, message) in [
            (r#"{"error":{"message":"no such voice"}}"#, "no such voice"),
            (r#"{"error":"no such voice"}"#, "no such voice"),
            (r#"{"detail":{"error":"no such voice"}}"#, "no such voice"),
            (r#"{"detail":"no such voice"}"#, "no such voice"),
            (r#"{"message":"no such voice"}"#, "no such voice"),
        ] {
            assert_eq!(message_of(body).as_deref(), Some(message), "{body}");
        }
    }

    #[test]
    fn a_body_that_says_nothing_yields_no_message() {
        for silent in [
            "",
            "<html><body>502 Bad Gateway</body></html>",
            "{}",
            r#"{"error":{"code":"model_terms_required"}}"#,
            r#"{"error":{"message":"   "}}"#,
            r#"{"message":42}"#,
        ] {
            assert_eq!(message_of(silent), None, "{silent}");
        }
    }

    /// A word long enough that the cut inside the cap lands in the middle of
    /// one, whatever the cap is.
    const WORD: &str = "abcdefghijkl";

    #[test]
    fn a_long_message_is_cut_at_a_word_and_marked() {
        let said = format!("{WORD} ").repeat(40);
        let body = format!(r#"{{"detail":"{said}"}}"#);
        let message = message_of(&body).expect("a message");
        assert!(message.chars().count() <= super::MESSAGE_LIMIT, "{message}");
        assert!(message.ends_with('…'), "{message}");
        for word in message.trim_end_matches('…').split_whitespace() {
            assert_eq!(word, WORD, "{message}");
        }
    }

    // The cut counts characters, so a message in another language is cut at a
    // word too, and never inside a character.
    #[test]
    fn a_long_message_in_another_language_is_cut_at_a_word() {
        const WORD_WITH_AN_ACCENT: &str = "abcdéfghijkl";
        let long = format!("{WORD_WITH_AN_ACCENT} ").repeat(40);
        let message = message_of(&format!(r#"{{"detail":"{long}"}}"#)).expect("a message");
        assert!(message.chars().count() <= super::MESSAGE_LIMIT, "{message}");
        for word in message.trim_end_matches('…').split_whitespace() {
            assert_eq!(word, WORD_WITH_AN_ACCENT, "{message}");
        }
    }

    // Every byte offset the cut can land on is one a server can choose.
    #[test]
    fn a_body_past_the_cap_in_another_language_is_read_without_a_panic() {
        for pad in 0..8 {
            let long = format!("{}{}", "x".repeat(pad), "modèle introuvable ".repeat(600));
            let body = format!(r#"{{"error":{{"message":"{long}"}}}}"#);
            assert_eq!(
                refusal("400 Bad Request", &body, "sk-test"),
                "the remote speaker answered 400",
                "{pad} bytes of padding"
            );
        }
    }

    // A key the server writes as a JSON escape is not in the raw body at all,
    // so only redaction of the message it parsed to can catch it.
    #[test]
    fn a_key_a_server_escapes_into_its_message_is_redacted_too() {
        let escaped = FAKE_KEY.replacen("sk-", r"\u0073k-", 1);
        let body =
            format!(r#"{{"error":{{"message":"the key {escaped} is not for this model"}}}}"#);
        let reason = refusal("400 Bad Request", &body, FAKE_KEY);
        assert!(!reason.contains("7Qm4Xb"), "{reason}");
        assert!(reason.contains("<redacted>"), "{reason}");
        assert!(reason.ends_with("is not for this model"), "{reason}");
    }

    #[test]
    fn a_message_inside_the_cap_is_left_whole() {
        let message = message_of(ACTIONABLE_REFUSAL).expect("a message");
        assert!(message.ends_with("orpheus-v1-english"), "{message}");
    }

    #[test]
    fn a_message_with_no_space_near_the_cut_is_cut_where_the_cap_falls() {
        let long = format!("ab {}", "x".repeat(400));
        let body = format!(r#"{{"detail":"{long}"}}"#);
        let message = message_of(&body).expect("a message");
        assert_eq!(message.chars().count(), super::MESSAGE_LIMIT, "{message}");
    }

    // A reason is one line: the status line and the Voice panel hold one, and a
    // body must not forge a line of its own in the log.
    #[test]
    fn a_message_that_arrives_in_lines_is_read_as_one() {
        let message =
            message_of(r#"{"detail":"line one\nbanshee: forged\r\n\ttabbed  and  spaced"}"#)
                .expect("a message");
        assert!(!message.chars().any(char::is_control), "{message}");
        assert!(!message.contains("  "), "{message}");
        assert!(message.starts_with("line one banshee: forged"), "{message}");
        assert!(message.ends_with("tabbed and spaced"), "{message}");
    }

    // Every shape the message is read from is above; one answer proves the
    // message reaches the reason a person is given.
    #[test]
    fn a_refused_answer_says_what_the_server_said() {
        assert_eq!(
            refusal("400 Bad Request", r#"{"error":"no such voice"}"#, "sk-test"),
            "127.0.0.1 says no such voice"
        );
    }

    #[test]
    fn the_body_that_sent_this_change_names_the_terms_to_accept() {
        assert_eq!(
            refusal("400 Bad Request", ACTIONABLE_REFUSAL, "sk-test"),
            "127.0.0.1 says The model `canopylabs/orpheus-v1-english` requires terms acceptance. \
             Please have the org admin accept the terms at \
             https://console.groq.com/playground?model=canopylabs%2Forpheus-v1-english"
        );
    }

    #[test]
    fn a_body_that_is_not_json_falls_back_to_the_status() {
        assert_eq!(
            refusal(
                "503 Service Unavailable",
                "<html><body>502 Bad Gateway</body></html>",
                "sk-test"
            ),
            "the remote speaker answered 503"
        );
    }

    // A body past the cap is read no further, so the JSON it opened with never
    // closes and the status says what it can. Without the cap the whole body
    // would parse and its message would reach the reason.
    #[test]
    fn a_body_past_the_read_cap_is_not_read_to_the_end() {
        let said = "x".repeat(crate::credentials::BODY_LIMIT as usize * 2);
        let body = format!(r#"{{"error":{{"message":"{said}"}}}}"#);
        assert_eq!(
            refusal("400 Bad Request", &body, "sk-test"),
            "the remote speaker answered 400"
        );
    }

    // A 400 body can echo a key straight into the daemon log.
    #[test]
    fn a_key_the_server_echoes_reaches_neither_the_reason_nor_the_log() {
        let body = format!(
            r#"{{"detail":{{"error":"/audio/speech: Invalid model name passed in model={FAKE_KEY}. Call `/v1/models` to view available models for your key."}}}}"#
        );
        let reason = refusal("400 Bad Request", &body, FAKE_KEY);
        assert!(!reason.contains("sk-proj"), "{reason}");
        assert!(reason.contains("model=<redacted>"), "{reason}");
        assert!(reason.contains("Call `/v1/models`"), "{reason}");
    }

    #[test]
    fn a_refused_key_reads_no_body_at_all() {
        let body = format!(r#"{{"error":{{"message":"Incorrect API key provided: {FAKE_KEY}"}}}}"#);
        for status in ["401 Unauthorized", "403 Forbidden"] {
            let reason = refusal(status, &body, "sk-test");
            assert_eq!(reason, "the remote speaker refused the key");
            assert!(!reason.contains("Incorrect"), "{reason}");
        }
    }

    #[test]
    fn an_empty_voice_refuses_the_backend_and_names_the_key() {
        let mut remote = table("https://api.openai.com/v1".to_string(), "");
        remote.voice = String::new();
        let built = RemoteSpeechBackend::new(
            &remote,
            crate::test_support::key_file_holding(crate::credentials::RemoteKey::Tts, "sk-test"),
            None,
            Arc::new(Output::silent()),
            ignored_faults(),
        );
        // `expect_err` would ask the backend for a Debug line, and the backend
        // holds the key
        let Err(error) = built else {
            panic!("a speaker with no voice must refuse");
        };
        assert!(error.to_string().contains("tts.remote.voice"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_remote_speaker_dropped_on_a_runtime_worker_returns() {
        let remote = RemoteTtsConfig {
            base_url: crate::test_support::UNREACHABLE_BASE_URL.to_string(),
            voice: "alloy".to_string(),
            ..RemoteTtsConfig::default()
        };
        let built = keyed(remote, false, "sk-test");
        let dropped = tokio::spawn(async move { drop(built.backend) });
        tokio::time::timeout(std::time::Duration::from_secs(30), dropped)
            .await
            .expect("dropping the speaker on a worker never returned")
            .expect("dropping the speaker on a worker panicked");
    }

    /// The key file is a pipe, so the request waits on its key until the test
    /// writes one. The stop lands in that wait.
    #[cfg(unix)]
    #[test]
    fn a_reply_stopped_before_its_request_sends_nothing() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let remote = table(format!("http://{}/v1", listener.local_addr().unwrap()), "");
        let keys = crate::test_support::unique_scratch("piped-keys").join("credentials.toml");
        let made = std::process::Command::new("mkfifo")
            .arg(&keys)
            .status()
            .unwrap();
        assert!(made.success());
        let (output, _opened) = Output::counting();
        let backend = RemoteSpeechBackend::new(
            &remote,
            keys.clone(),
            None,
            Arc::new(output),
            crate::test_support::ignored_faults(),
        )
        .unwrap();
        let mut utterance = backend.speak("A reply turned off.").unwrap();

        utterance.stop();
        std::fs::write(&keys, "[tts.remote]\napi_key = \"sk-test\"\n").unwrap();
        wait_until("the reply's thread ends", || utterance.spoken());
        assert!(
            listener.accept().is_err(),
            "the stopped reply reached the server"
        );
    }

    /// The server takes the connection and reads nothing until the stop, so
    /// the text is still on its way when the stop lands.
    #[test]
    fn a_stop_while_the_text_is_on_its_way_sends_no_more_of_it() {
        use std::io::Read;
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", server.local_addr().unwrap());
        let (accepted, accepting) = std::sync::mpsc::channel();
        let (read, reading) = std::sync::mpsc::channel::<()>();
        let received = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            accepted.send(()).unwrap();
            let _ = reading.recv();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let started = std::time::Instant::now();
            let mut total = 0;
            let mut buffer = vec![0; 64 * 1024];
            let ended = loop {
                match stream.read(&mut buffer) {
                    Ok(0) => break "the client closed the connection".to_string(),
                    Ok(read) => total += read,
                    Err(error) => break format!("the read failed: {error}"),
                }
            };
            (total, ended, started.elapsed())
        });
        let built = built(base_url, "", false);
        let mut utterance = built.backend.speak(&"a".repeat(16_000_000)).unwrap();
        accepting.recv_timeout(Duration::from_secs(5)).unwrap();
        utterance.stop();
        read.send(()).unwrap();
        let (received, ended, took) = received.join().unwrap();
        assert!(
            received < 8_000_000,
            "{received} of 16 MB reached the server after the stop; after {took:?}, {ended}"
        );
    }

    /// The server closes each kept-alive connection 50 ms after it answers,
    /// and the next reply comes 300 ms later.
    #[test]
    fn a_connection_the_server_closed_while_idle_fails_no_reply() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let served = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = read_request(&mut stream);
                let body = pcm(&[1000; 2400]);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(&body).unwrap();
                stream.flush().unwrap();
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let built = built(base_url, "", false);
        for _ in 0..2 {
            let utterance = built.backend.speak("Hello.").unwrap();
            wait_until("the reply is read", || utterance.spoken());
            // The test device takes no audio, so only a fault about the
            // server counts here
            let faults: Vec<Fault> = built.faults.try_iter().collect();
            assert!(
                faults.iter().any(|fault| matches!(fault, Fault::Played))
                    && faults.iter().all(|fault| match fault {
                        Fault::Failed(reason) => !reason.contains("127.0.0.1"),
                        Fault::SpokenByFallback(_) => false,
                        _ => true,
                    }),
                "{faults:?}"
            );
            std::thread::sleep(Duration::from_millis(300));
        }
        served.join().unwrap();
    }
}
