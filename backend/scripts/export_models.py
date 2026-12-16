"""
Export the bundled ONNX models used by the Rust backend.

Provenance script (run once; outputs are committed under backend/models/):
  - silero_vad.onnx    : official Silero VAD ONNX (MIT, snakers4/silero-vad)
  - voice_encoder.onnx : Resemblyzer GE2E VoiceEncoder (Apache-2.0, resemble-ai/Resemblyzer),
                         exported from its bundled pretrained.pt

It also writes a parity fixture (tests/fixtures/voiceprint_reference.*) produced by the
legacy Python VoiceprintEngine so the Rust mel + ONNX pipeline can be checked against it.

Usage (CPU only, Linux/macOS/Windows):
  python -m venv .venv-export && . .venv-export/bin/activate
  pip install torch torchaudio --index-url https://download.pytorch.org/whl/cpu
  pip install --no-deps Resemblyzer==0.1.4
  pip install numpy onnx onnxruntime
  python backend/scripts/export_models.py
"""
import json
import math
import os
import sys
import urllib.request
import wave

import numpy as np
import torch

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
REPO = os.path.dirname(ROOT)
LEGACY = os.path.join(REPO, "legacy", "backend-python")
MODELS = os.path.join(ROOT, "models")
FIXTURES = os.path.join(ROOT, "tests", "fixtures")
SILERO_URL = "https://github.com/snakers4/silero-vad/raw/master/src/silero_vad/data/silero_vad.onnx"


def export_silero() -> None:
    dst = os.path.join(MODELS, "silero_vad.onnx")
    if not os.path.exists(dst):
        print("downloading", SILERO_URL)
        urllib.request.urlretrieve(SILERO_URL, dst)
    import onnxruntime as ort

    sess = ort.InferenceSession(dst, providers=["CPUExecutionProvider"])
    print("silero inputs:", [(i.name, i.shape, i.type) for i in sess.get_inputs()])
    print("silero outputs:", [(o.name, o.shape) for o in sess.get_outputs()])


def export_voice_encoder() -> None:
    sys.path.insert(0, LEGACY)
    from diarization.embedding import _stub_webrtcvad

    _stub_webrtcvad()
    from resemblyzer.voice_encoder import VoiceEncoder

    encoder = VoiceEncoder(device="cpu", verbose=False).eval()
    dst = os.path.join(MODELS, "voice_encoder.onnx")
    torch.onnx.export(
        encoder,
        (torch.zeros(2, 160, 40),),
        dst,
        input_names=["mels"],
        output_names=["embeds"],
        dynamic_axes={"mels": {0: "batch"}, "embeds": {0: "batch"}},
        opset_version=17,
        dynamo=False,
    )
    import onnxruntime as ort

    sess = ort.InferenceSession(dst, providers=["CPUExecutionProvider"])
    probe = torch.randn(3, 160, 40).abs()
    with torch.no_grad():
        ref = encoder(probe).numpy()
    got = sess.run(None, {"mels": probe.numpy()})[0]
    print("voice_encoder onnx max abs diff:", float(np.abs(ref - got).max()))


def synth_speech(seconds: float, f0: float, seed: int) -> np.ndarray:
    """Deterministic voiced-like signal: harmonics + syllable-rate AM + light noise."""
    sr = 16000
    t = np.arange(int(seconds * sr)) / sr
    rng = np.random.default_rng(seed)
    sig = np.zeros_like(t)
    for k in range(1, 12):
        sig += (1.0 / k) * np.sin(2 * math.pi * f0 * k * t + rng.uniform(0, 2 * math.pi))
    env = 0.5 * (1 + np.sin(2 * math.pi * 4.0 * t))
    sig = sig * env + 0.01 * rng.standard_normal(len(t))
    return (sig / np.abs(sig).max() * 0.5).astype(np.float32)


def write_fixture() -> None:
    sys.path.insert(0, LEGACY)
    from diarization.embedding import VoiceprintEngine

    engine = VoiceprintEngine()
    assert engine.load(), engine.load_error
    wav = synth_speech(3.0, 140.0, 7)
    pcm = (np.clip(wav, -1, 1) * 32767).astype("<i2")
    with wave.open(os.path.join(FIXTURES, "voiceprint_reference.wav"), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(16000)
        wf.writeframes(pcm.tobytes())
    emb = engine.embed(pcm.tobytes())
    mel = engine._wav_to_mel(engine._pcm16_to_float(pcm.tobytes()))
    with open(os.path.join(FIXTURES, "voiceprint_reference.json"), "w") as f:
        json.dump(
            {
                "embedding": [float(x) for x in emb],
                "mel_frames": int(mel.shape[0]),
                "mel_frame10": [float(x) for x in mel[10]],
                "fbanks_col5": [float(x) for x in engine._mel_fbanks[:, 5]],
            },
            f,
        )
    print("fixture written, embedding norm", float(np.linalg.norm(emb)))


if __name__ == "__main__":
    os.makedirs(MODELS, exist_ok=True)
    os.makedirs(FIXTURES, exist_ok=True)
    export_silero()
    export_voice_encoder()
    write_fixture()
