import { useEffect, useRef, useState, type ComponentProps } from "react";
import { invoke } from "@tauri-apps/api/core";
import ChatModels from "./ChatModels";
import { messages } from "./i18n";
import type { EndpointKind, ModelTestResult } from "./types";

type Props = Omit<ComponentProps<typeof ChatModels>, "onTest" | "onRefresh" | "begin" | "end"> & {
  endpoint: EndpointKind;
  configured: boolean;
  draftDirty: boolean;
  endpointLabel: (kind: EndpointKind) => string;
  onBusyChange: (busy: boolean) => void;
};

type TestRun = { version: string; results: ModelTestResult[] | null };

export default function ModelControls({
  endpoint, configured, draftDirty, endpointLabel, onBusyChange, onSaved, ...modelProps
}: Props) {
  const { language, disabled, scrubValue, version } = modelProps;
  const t = messages[language];
  const busy = useRef(false);
  const testGeneration = useRef(0);
  const [testing, setTesting] = useState(false);
  const [run, setRun] = useState<TestRun>();
  const [showChatModels, setShowChatModels] = useState(false);
  const [voiceConsentVersion, setVoiceConsentVersion] = useState<string>();
  const voiceConsentChecked = voiceConsentVersion === version;
  const currentRun = run?.version === version && !draftDirty ? run : undefined;

  useEffect(() => {
    setRun(undefined);
    setVoiceConsentVersion(undefined);
    return () => { testGeneration.current += 1; };
  }, [version]);

  function clearResults() {
    testGeneration.current += 1;
    setRun(undefined);
  }

  function begin() {
    if (disabled || busy.current) return false;
    busy.current = true;
    onBusyChange(true);
    clearResults();
    return true;
  }

  function end() {
    busy.current = false;
    onBusyChange(false);
  }

  async function test(batch: boolean, chatId: string | null = null) {
    if (draftDirty || !begin()) return;
    const generation = testGeneration.current;
    const voiceConsent = (batch || endpoint === "cosyvoice") && voiceConsentChecked;
    if (voiceConsent) setVoiceConsentVersion(undefined);
    setTesting(true);
    try {
      const results = batch
        ? (await invoke<ModelTestResult[]>("model_test_all", { voiceConsent })).map((result) => ({
            ...result, audio_mime: null, audio_base64: null,
          }))
        : [await invoke<ModelTestResult>("model_test", { endpoint, chatId, voiceConsent })];
      if (generation === testGeneration.current) setRun({ version, results });
    } catch {
      if (generation === testGeneration.current) setRun({ version, results: null });
    } finally {
      setTesting(false);
      end();
    }
  }

  return (
    <section className="model-controls" aria-labelledby="model-interaction-title">
      <div className="card-top">
        <h2 id="model-interaction-title">{t.modelInteraction}</h2>
        <div className="model-actions">
          {endpoint === "openai" && (
            <button type="button" disabled={disabled} aria-expanded={showChatModels} aria-controls="chat-model-management"
              onClick={async () => {
                if (draftDirty && !(await modelProps.confirm(t.dirtyPrompt))) return;
                modelProps.onDirtyChange(false);
                setShowChatModels(!showChatModels);
              }}>
              {t.chatModels}
            </button>
          )}
          {endpoint !== "openai" && (
            <button type="button" disabled={disabled || draftDirty || !configured} onClick={() => void test(false)}>
              {t.modelTest}
            </button>
          )}
          <button type="button" disabled={disabled || draftDirty || testing} onClick={() => void test(true)}>
            {t.modelTestAll}
          </button>
        </div>
      </div>
      <p className="model-warning">{t.modelInteractionWarning}</p>
      <label className="model-consent">
        <input type="checkbox" checked={voiceConsentChecked} disabled={disabled || draftDirty}
          aria-labelledby="model-voice-consent-label" aria-describedby="model-voice-consent-help"
          onChange={(event) => setVoiceConsentVersion(event.target.checked ? version : undefined)} />
        <span>
          <span id="model-voice-consent-label">{t.modelVoiceConsent}</span>
          <small id="model-voice-consent-help">{t.modelVoiceConsentHelp}</small>
        </span>
      </label>
      {testing && <p role="status">{t.modelTesting}</p>}
      {currentRun && (currentRun.results ? (
        currentRun.results.length ? (
          <ul className="model-results" aria-live="polite">
            {currentRun.results.map((result) => (
              <li key={`${result.endpoint}:${result.chat_id ?? ""}`} className={`probe-result ${result.ok ? "" : "error"}`}>
                <strong>{endpointLabel(result.endpoint)} · {scrubValue(result.model)}</strong>
                <span>{testStatus(result, t)}</span>
                {result.status !== null && <span>HTTP {result.status}</span>}
                {result.code.toLowerCase() !== "voice_consent_required" && <span>{result.latency_ms} ms</span>}
                {result.ok && result.endpoint === "cosyvoice" && result.audio_base64 && /^audio\/[\w.+-]+$/i.test(result.audio_mime ?? "") && (
                  <TestSpeech language={language} base64={result.audio_base64} />
                )}
              </li>
            ))}
          </ul>
        ) : <p role="status">{t.modelTestEmpty}</p>
      ) : <p className="status error" role="alert">{t.modelTestUnavailable}</p>)}
      {endpoint === "openai" && (
        <div id="chat-model-management" hidden={!showChatModels}>
          {showChatModels && <ChatModels {...modelProps} begin={begin} end={end} onSaved={onSaved}
            onTest={(id) => void test(false, id)} onRefresh={clearResults} />}
        </div>
      )}
    </section>
  );
}

function testStatus(result: ModelTestResult, t: (typeof messages)[keyof typeof messages]) {
  if (result.ok) return t.modelTestPassed;
  switch (result.code.toLowerCase()) {
    case "unauthorized": return t.testUnauthorized;
    case "timeout": return t.testTimeout;
    case "network": return t.testNetwork;
    case "client": return t.testClient;
    case "redirect": return t.testRedirect;
    case "endpoint_unsupported": return t.modelTestUnsupported;
    case "voice_consent_required": return t.modelVoiceConsentRequired;
    case "invalid_response": return t.modelTestInvalidResponse;
    case "response_too_large": return t.modelTestResponseTooLarge;
    default: return t.modelTestFailed;
  }
}

function TestSpeech({ language, base64 }: { language: Props["language"]; base64: string }) {
  const t = messages[language];
  const context = useRef<AudioContext | null>(null);
  const [state, setState] = useState<"ready" | "playing" | "played" | "error">("ready");

  function release() {
    const active = context.current;
    context.current = null;
    void active?.close().catch(() => {});
  }
  useEffect(() => release, []);

  async function play() {
    if (context.current || state === "played") return;
    let active: AudioContext | undefined;
    setState("playing");
    try {
      active = new AudioContext();
      context.current = active;
      // Decode the IPC bytes directly so the player needs no media URL.
      const bytes = Uint8Array.from(atob(base64), (character) => character.charCodeAt(0));
      const [buffer] = await Promise.all([active.decodeAudioData(bytes.buffer), active.resume()]);
      if (context.current !== active) return;
      const source = active.createBufferSource();
      source.buffer = buffer;
      source.connect(active.destination);
      source.onended = () => {
        if (context.current !== active) return;
        release();
        setState("played");
      };
      source.start();
    } catch {
      if (active && context.current !== active) return;
      release();
      setState("error");
    }
  }

  return (
    <>
      <button type="button" disabled={state === "playing" || state === "played"} onClick={() => void play()}>
        {state === "played" ? t.modelPlayed : t.modelPlay}
      </button>
      {state === "error" && <span role="alert">{t.modelPlaybackFailed}</span>}
    </>
  );
}
