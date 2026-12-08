#!/usr/bin/env python3
"""Batch-transcribe archived meeting audio into one merged transcript per meeting.

Meeting audio lives under ``--audio-dir`` as pairs of 48 kHz PCM WAV files
named ``<YYYYMMDDTHHMMSS>_auto_ms-teams_{mic,loopback}.wav`` (``_manual_``
variants included). Each meeting's files are transcribed through Lemonade
Server's OpenAI-compatible transcription endpoint (Whisper-Large-v3-Turbo,
whisper.cpp) and merged into ONE chronological transcript per meeting at
``<out-dir>/<YYYYMMDDTHHMMSS>.txt`` with lines ``[HH:MM:SS] [mic] text`` /
``[loopback]``. Language is never pinned: every slice is auto-detected
(Cantonese / Mandarin / English mixed meetings).

Files are uploaded in 5-minute slices so long recordings stay bounded in
request size and each slice gets its own language detection.

Idempotent: meetings whose transcript file already exists are skipped, so
reruns resume an interrupted archive run.

Non-speech hallucinations (Whisper's signature repetition loops on silence,
hold music, echo) are filtered two ways: segments with high no-speech
probability and low confidence are dropped, and runs of 4+ identical
consecutive lines are collapsed to their first few occurrences.

Stdlib only (tested with Python 3.12 on Ubuntu-24.04). Run from WSL against
the Windows-host Lemonade over Tailscale (the hub inference contract):

    python3 scripts/transcribe_meetings.py --base-url http://100.90.73.98:11434
"""

import argparse
import json
import os
import sys
import tempfile
import urllib.error
import urllib.request
import uuid
import wave

BASE_URL_DEFAULT = "http://127.0.0.1:11434"
AUDIO_DIR_DEFAULT = "/home/joechk/activity-server-data/media/audio"
OUT_DIR_DEFAULT = "/home/joechk/activity-server-data/media/transcripts"
MODEL = "Whisper-Large-v3-Turbo"
SLICE_SECONDS = 300
REQUEST_TIMEOUT_SECONDS = 1800
TIMESTAMP_LEN = len("YYYYMMDDTHHMMSS")
NO_SPEECH_PROB_MAX = 0.6
AVG_LOGPROB_MIN = -1.0
LOOP_GAP_SECONDS = 15
LOOP_RUN_MIN = 4


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-url", default=BASE_URL_DEFAULT)
    parser.add_argument("--audio-dir", default=AUDIO_DIR_DEFAULT)
    parser.add_argument("--out-dir", default=OUT_DIR_DEFAULT)
    parser.add_argument(
        "--limit",
        type=int,
        default=None,
        help="Transcribe only the first N meetings (chronological).",
    )
    return parser.parse_args()


def find_meetings(audio_dir):
    """Group WAV files into meetings: timestamp -> [(channel, path), ...]."""
    meetings = {}
    for dirpath, _dirnames, filenames in os.walk(audio_dir):
        for filename in filenames:
            if not filename.endswith(".wav"):
                continue
            stem = filename[: -len(".wav")]
            channel = stem.rsplit("_", 1)[-1]
            timestamp = stem[:TIMESTAMP_LEN]
            is_timestamp = (
                len(stem) >= TIMESTAMP_LEN
                and timestamp[8] == "T"
                and timestamp[:8].isdigit()
                and timestamp[9:].isdigit()
            )
            if not is_timestamp or channel not in ("mic", "loopback"):
                print(f"SKIP unexpected file name: {filename}", flush=True)
                continue
            meetings.setdefault(timestamp, []).append((channel, os.path.join(dirpath, filename)))
    for files in meetings.values():
        files.sort(key=lambda entry: (entry[0], entry[1]))
    return dict(sorted(meetings.items()))


def write_slice(src_path, start_sec, duration_sec, dst_path):
    """Copy [start_sec, start_sec+duration_sec) of PCM frames into dst_path."""
    with wave.open(src_path, "rb") as src:
        frame_rate = src.getframerate()
        src.setpos(start_sec * frame_rate)
        remaining = duration_sec * frame_rate
        with wave.open(dst_path, "wb") as dst:
            dst.setnchannels(src.getnchannels())
            dst.setsampwidth(src.getsampwidth())
            dst.setframerate(frame_rate)
            while remaining > 0:
                frames = src.readframes(min(remaining, frame_rate))
                if not frames:
                    break
                dst.writeframes(frames)
                remaining -= len(frames) // (src.getsampwidth() * src.getnchannels())


def transcribe_slice(base_url, wav_path):
    """POST one WAV slice; return the parsed transcription JSON."""
    boundary = uuid.uuid4().hex
    body = bytearray()
    for name, value in (("model", MODEL), ("response_format", "verbose_json")):
        body += f"--{boundary}\r\n".encode()
        body += f'Content-Disposition: form-data; name="{name}"\r\n\r\n'.encode()
        body += f"{value}\r\n".encode()
    body += f"--{boundary}\r\n".encode()
    body += (
        'Content-Disposition: form-data; name="file"; '
        f'filename="{os.path.basename(wav_path)}"\r\n'
    ).encode()
    body += b"Content-Type: audio/wav\r\n\r\n"
    with open(wav_path, "rb") as wav_file:
        body += wav_file.read()
    body += b"\r\n"
    body += f"--{boundary}--\r\n".encode()
    request = urllib.request.Request(
        f"{base_url}/api/v1/audio/transcriptions",
        data=bytes(body),
        headers={"Content-Type": f"multipart/form-data; boundary={boundary}"},
    )
    with urllib.request.urlopen(request, timeout=REQUEST_TIMEOUT_SECONDS) as response:
        payload = json.loads(response.read())
    if "segments" not in payload:
        raise ValueError(f"unexpected transcription response: {str(payload)[:200]}")
    return payload


def looks_like_hallucination(segment):
    no_speech_prob = segment.get("no_speech_prob")
    avg_logprob = segment.get("avg_logprob")
    if no_speech_prob is None or avg_logprob is None:
        return False
    return no_speech_prob > NO_SPEECH_PROB_MAX and avg_logprob < AVG_LOGPROB_MIN


def transcribe_file(base_url, channel, wav_path):
    """Transcribe one WAV as time-ordered (start, channel, text) lines."""
    lines = []
    with wave.open(wav_path, "rb") as src:
        total_frames = src.getnframes()
        frame_rate = src.getframerate()
    total_slices = (total_frames + frame_rate * SLICE_SECONDS - 1) // (
        frame_rate * SLICE_SECONDS
    )
    with tempfile.TemporaryDirectory() as slice_dir:
        for slice_index in range(total_slices):
            offset = slice_index * SLICE_SECONDS
            slice_path = os.path.join(slice_dir, f"slice_{slice_index:04d}.wav")
            write_slice(wav_path, offset, SLICE_SECONDS, slice_path)
            payload = transcribe_slice(base_url, slice_path)
            segments = payload.get("segments", [])
            kept_segments = 0
            for segment in segments:
                text = segment["text"].strip()
                if not text or looks_like_hallucination(segment):
                    continue
                lines.append((offset + segment["start"], channel, text))
                kept_segments += 1
            detected = payload.get("detected_language") or payload.get("language") or "?"
            print(
                f"    {os.path.basename(wav_path)} slice {slice_index + 1}/{total_slices}"
                f" ({detected}, {kept_segments}/{len(segments)} segments kept)",
                flush=True,
            )
    return lines


def collapse_repetition_loops(lines):
    """Drop repeats in a run of identical consecutive lines (loop signature)."""
    kept = []
    run_channel = None
    run_text = None
    run_last_start = None
    run_length = 0
    for start, channel, text in lines:
        same_run = (
            channel == run_channel
            and text == run_text
            and run_last_start is not None
            and start - run_last_start <= LOOP_GAP_SECONDS
        )
        if same_run:
            run_length += 1
            run_last_start = start
            if run_length < LOOP_RUN_MIN:
                kept.append((start, channel, text))
            continue
        kept.append((start, channel, text))
        run_channel, run_text, run_last_start, run_length = channel, text, start, 1
    return kept


def format_timestamp(seconds):
    seconds = max(0, round(seconds))
    hours, remainder = divmod(seconds, 3600)
    minutes, secs = divmod(remainder, 60)
    return f"{hours:02d}:{minutes:02d}:{secs:02d}"


def transcribe_meeting(base_url, timestamp, files, out_path):
    """Transcribe all files of one meeting; write the merged transcript atomically."""
    merged_lines = []
    for channel, wav_path in files:
        print(f"  [{channel}] {os.path.basename(wav_path)}", flush=True)
        merged_lines.extend(collapse_repetition_loops(transcribe_file(base_url, channel, wav_path)))
    merged_lines.sort(key=lambda line: (line[0], line[1]))
    part_path = out_path + ".part"
    with open(part_path, "w", encoding="utf-8") as out_file:
        for start, channel, text in merged_lines:
            out_file.write(f"[{format_timestamp(start)}] [{channel}] {text}\n")
    os.replace(part_path, out_path)
    print(f"  wrote {out_path} ({len(merged_lines)} lines)", flush=True)


def main():
    args = parse_args()
    meetings = find_meetings(args.audio_dir)
    if args.limit is not None:
        meetings = dict(list(meetings.items())[: args.limit])
    print(
        f"{len(meetings)} meetings to transcribe (model {MODEL}, base-url {args.base_url})",
        flush=True,
    )
    os.makedirs(args.out_dir, exist_ok=True)
    failed = []
    for index, (timestamp, files) in enumerate(meetings.items(), start=1):
        out_path = os.path.join(args.out_dir, f"{timestamp}.txt")
        if os.path.exists(out_path):
            print(f"[{index}/{len(meetings)}] {timestamp}: exists, skipped", flush=True)
            continue
        print(f"[{index}/{len(meetings)}] {timestamp}: {len(files)} file(s)", flush=True)
        try:
            transcribe_meeting(args.base_url, timestamp, files, out_path)
        except (urllib.error.URLError, OSError, ValueError, json.JSONDecodeError) as error:
            part_path = out_path + ".part"
            if os.path.exists(part_path):
                os.remove(part_path)
            print(f"  FAILED {timestamp}: {error}", flush=True)
            failed.append(timestamp)
    if failed:
        print(f"DONE with {len(failed)} failed meeting(s): {', '.join(failed)}", flush=True)
        sys.exit(1)
    print("DONE all meetings transcribed", flush=True)


if __name__ == "__main__":
    main()
