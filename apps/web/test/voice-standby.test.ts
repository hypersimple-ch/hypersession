import { describe, expect, test } from "bun:test";
import {
  AudioFrameRingBuffer,
  ConversationHistoryBuffer,
  IdleActivityTracker,
  LocalSpeechDetector,
  WakeAudioBuffer,
  computeRms,
} from "../src/lib/voiceStandby.ts";

function makeConstantFrame(amplitude: number, length = 1200): Float32Array {
  const frame = new Float32Array(length);
  frame.fill(amplitude);
  return frame;
}

describe("LocalSpeechDetector", () => {
  test("ignores silence and rejects single-frame transient clicks", () => {
    const detector = new LocalSpeechDetector({ minSpeechFrames: 2 });

    const silent = detector.processFrame(makeConstantFrame(0.002));
    expect(silent.isSpeechFrame).toBe(false);
    expect(silent.speechConfirmed).toBe(false);

    // Single transient spike (e.g. keystroke) should not confirm speech.
    const spike = detector.processFrame(makeConstantFrame(0.08));
    expect(spike.isSpeechFrame).toBe(true);
    expect(spike.speechConfirmed).toBe(false);

    // Next frame drops back to silence -> counter resets.
    const afterSpike = detector.processFrame(makeConstantFrame(0.002));
    expect(afterSpike.isSpeechFrame).toBe(false);
    expect(afterSpike.speechConfirmed).toBe(false);
  });

  test("confirms sustained speech across consecutive frames", () => {
    const detector = new LocalSpeechDetector({ minSpeechFrames: 2 });

    const f1 = detector.processFrame(makeConstantFrame(0.05));
    expect(f1.isSpeechFrame).toBe(true);
    expect(f1.speechConfirmed).toBe(false);

    const f2 = detector.processFrame(makeConstantFrame(0.05));
    expect(f2.isSpeechFrame).toBe(true);
    expect(f2.speechConfirmed).toBe(true);
  });

  test("adapts to steady ambient noise floor without false-triggering", () => {
    const detector = new LocalSpeechDetector({
      minRmsThreshold: 0.018,
      noiseFloorMultiplier: 3.0,
      initialNoiseFloor: 0.008,
      noiseAlpha: 0.2,
      minSpeechFrames: 2,
    });

    // Feed steady ambient fan noise (0.014) -> noise floor rises above 0.012, threshold rises > 0.036.
    for (let i = 0; i < 20; i++) {
      const res = detector.processFrame(makeConstantFrame(0.014));
      expect(res.speechConfirmed).toBe(false);
    }
    expect(detector.currentNoiseFloor).toBeGreaterThan(0.012);

    // Moderate noise bump (0.025) stays below adapted threshold (~0.042).
    expect(detector.processFrame(makeConstantFrame(0.025)).isSpeechFrame).toBe(false);

    // Clear speech (0.07) above adapted threshold triggers after 2 frames.
    expect(detector.processFrame(makeConstantFrame(0.07)).speechConfirmed).toBe(false);
    expect(detector.processFrame(makeConstantFrame(0.07)).speechConfirmed).toBe(true);
  });

  test("computes RMS accurately and handles empty input", () => {
    expect(computeRms(new Float32Array(0))).toBe(0);
    expect(computeRms(makeConstantFrame(0.25, 16))).toBeCloseTo(0.25, 6);
  });
});

describe("AudioFrameRingBuffer & WakeAudioBuffer", () => {
  test("ring buffer retains only the latest N frames in chronological order", () => {
    const ring = new AudioFrameRingBuffer(3);
    ring.push(makeConstantFrame(1, 2));
    ring.push(makeConstantFrame(2, 2));
    ring.push(makeConstantFrame(3, 2));
    ring.push(makeConstantFrame(4, 2));
    expect(ring.size).toBe(3);

    const drained = ring.drain();
    expect(drained.map((f) => f[0])).toEqual([2, 3, 4]);
    expect(ring.size).toBe(0);
  });

  test("wake buffer seeds pre-roll frames, appends live speech, and caps length", () => {
    const wake = new WakeAudioBuffer(4);
    wake.seed([makeConstantFrame(1, 2), makeConstantFrame(2, 2)]);
    wake.push(makeConstantFrame(3, 2));
    wake.push(makeConstantFrame(4, 2));
    wake.push(makeConstantFrame(5, 2));
    expect(wake.size).toBe(4);

    const drained = wake.drain();
    expect(drained.map((f) => f[0])).toEqual([2, 3, 4, 5]);
    expect(wake.size).toBe(0);
  });
});

describe("ConversationHistoryBuffer", () => {
  test("records bounded turns and compacts tool call summaries", () => {
    const history = new ConversationHistoryBuffer(3, 80);
    history.push("user", "   "); // ignored
    history.push("user", "Check auth worker");
    history.recordToolCall("dispatch_to_worker", '{"worker":"Auth","message":"run tests"}', {
      ok: true,
    });
    history.push("assistant", "Dispatched to Auth.");
    history.push("context", "[SILENT_SYNC] user typed in Auth chat");

    const snap = history.snapshot();
    expect(snap).toHaveLength(3);
    expect(snap[0]?.role).toBe("tool");
    expect(snap[0]?.text).toContain("dispatch_to_worker");
    expect(snap[1]?.role).toBe("assistant");
    expect(snap[2]?.role).toBe("context");
  });
});

describe("IdleActivityTracker", () => {
  test("blocks sleep while user speaks, assistant responds, audio plays, or tools run", () => {
    const tracker = new IdleActivityTracker();

    expect(tracker.nextSleepDelayMs(1000, 30000)).toBe(30000);
    expect(tracker.nextSleepDelayMs(1000, 0)).toBeNull();

    tracker.setUserSpeaking(true);
    expect(tracker.nextSleepDelayMs(1000, 30000)).toBeNull();
    tracker.setUserSpeaking(false);

    tracker.setAssistantResponding(true);
    expect(tracker.nextSleepDelayMs(1000, 30000)).toBeNull();
    tracker.setAssistantResponding(false);

    tracker.setOutputAudioPlaying(true);
    expect(tracker.nextSleepDelayMs(1000, 30000)).toBeNull();
    tracker.setOutputAudioPlaying(false);

    tracker.beginToolCall();
    expect(tracker.nextSleepDelayMs(1000, 30000)).toBeNull();
    tracker.endToolCall();

    // Queued PCM playback extends idle delay until after playback ends.
    tracker.setPlaybackEndsAtMs(3500);
    expect(tracker.isBusy(2000)).toBe(true);
    expect(tracker.nextSleepDelayMs(2000, 30000)).toBe(31500);
    expect(tracker.isBusy(4000)).toBe(false);
    expect(tracker.nextSleepDelayMs(4000, 30000)).toBe(30000);
  });
});
