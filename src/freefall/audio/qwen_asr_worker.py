"""Persistent local worker process for Qwen3-ASR safetensors models.

Runs inside an environment with ``torch`` and ``qwen-asr`` installed (either the
current Python or an isolated ``FREEFALL_QWEN_ASR_PYTHON`` / ``qwen-asr-venv``).
Loads weights strictly from the SHA-256-verified local model directory
(``local_files_only=True``) so no network access happens at transcription time.

Protocol (UTF-8 JSON lines on stdin -> stdout; diagnostics go to stderr):
  -> {"cmd": "load", "model_dir": "/path/to/model"}
  <- {"ok": true, "device": "cuda:0", "gpu_name": "...", "dtype": "...", ...}
  -> {"cmd": "transcribe", "wav_path": "/path/to/clip.wav", "language": "Chinese"}
  <- {"ok": true, "text": "...", "device": "cuda:0", "transcribe_ms": 180.5, ...}
  -> {"cmd": "quit"}
  <- {"ok": true}
"""

from __future__ import annotations

import contextlib
import inspect
import io
import json
import os
import sys
import tempfile
import time
import wave
from pathlib import Path

# Keep voice-command decoding crisp and prevent runaway decode loops on noisy clips.
DEFAULT_MAX_NEW_TOKENS = 256
# Short silent clip used once after CUDA load so cuBLAS/cuDNN/SDPA kernels warm up
# during background preload rather than stalling the user's first spoken command.
_WARMUP_RATE = 16000
_WARMUP_SECONDS = 0.3


def _emit(out_stream, payload: dict[str, object]) -> None:
    try:
        out_stream.write(json.dumps(payload, ensure_ascii=False) + "\n")
        out_stream.flush()
    except BrokenPipeError:
        raise SystemExit(0) from None


def _log(msg: str) -> None:
    print(f"qwen_asr_worker: {msg}", file=sys.stderr, flush=True)


def _extract_text(result: object) -> str:
    if isinstance(result, str):
        return result.strip()
    if isinstance(result, list):
        parts: list[str] = []
        for item in result:
            text = getattr(item, "text", None)
            if isinstance(text, str) and text.strip():
                parts.append(text.strip())
            elif isinstance(item, dict) and isinstance(item.get("text"), str) and item["text"].strip():
                parts.append(item["text"].strip())
            elif isinstance(item, str) and item.strip():
                parts.append(item.strip())
        return " ".join(parts).strip()
    text = getattr(result, "text", None)
    if isinstance(text, str):
        return text.strip()
    if isinstance(result, dict) and isinstance(result.get("text"), str):
        return result["text"].strip()
    return str(result).strip() if result else ""


def _wav_duration_seconds(wav_path: str) -> float:
    try:
        with wave.open(wav_path, "rb") as wf:
            rate = wf.getframerate()
            frames = wf.getnframes()
            return (frames / rate) if rate > 0 else 0.0
    except Exception:
        return 0.0


def _select_cuda_device(torch_mod) -> tuple[int | None, list[str], str]:
    """Enumerate visible CUDA GPUs and choose the best discrete NVIDIA device.

    Returns ``(device_index_or_None, device_summaries, reason_if_none)``.
    Supports optional ``FREEFALL_QWEN_ASR_DEVICE`` override (``cpu`` or ``cuda:N``).
    """
    forced = os.environ.get("FREEFALL_QWEN_ASR_DEVICE", "").strip().lower()
    if forced == "cpu":
        return None, [], "FREEFALL_QWEN_ASR_DEVICE=cpu"

    torch_ver = str(getattr(torch_mod, "__version__", "unknown"))
    cuda_ver = str(getattr(getattr(torch_mod, "version", None), "cuda", None) or "none")
    cuda_vis = os.environ.get("CUDA_VISIBLE_DEVICES")
    vis_note = f", CUDA_VISIBLE_DEVICES={cuda_vis!r}" if cuda_vis is not None else ""

    try:
        avail = bool(torch_mod.cuda.is_available())
    except Exception as exc:
        return None, [], f"torch.cuda.is_available() raised {type(exc).__name__}: {exc}"

    if not avail:
        return (
            None,
            [],
            f"torch.cuda.is_available() is False (torch={torch_ver}, cuda={cuda_ver}{vis_note})",
        )

    try:
        count = int(torch_mod.cuda.device_count())
    except Exception as exc:
        return None, [], f"torch.cuda.device_count() raised {type(exc).__name__}: {exc}"

    if count <= 0:
        return None, [], f"no CUDA devices reported (torch={torch_ver}, cuda={cuda_ver}{vis_note})"

    candidates: list[tuple[tuple[int, int, int, int], int, str]] = []
    summaries: list[str] = []
    for idx in range(count):
        try:
            name = str(torch_mod.cuda.get_device_name(idx))
        except Exception:
            name = f"CUDA GPU {idx}"
        try:
            major, minor = torch_mod.cuda.get_device_capability(idx)
            cap = f"sm_{major}{minor}"
        except Exception:
            cap = "sm_?"
        free_b = 0
        total_b = 0
        try:
            free_b, total_b = torch_mod.cuda.mem_get_info(idx)
        except Exception:
            try:
                props = torch_mod.cuda.get_device_properties(idx)
                total_b = int(getattr(props, "total_memory", 0))
            except Exception:
                pass
        free_mb = free_b / (1024 * 1024)
        total_mb = total_b / (1024 * 1024)
        summary = f"cuda:{idx}: {name} (free={free_mb:.0f}MiB/total={total_mb:.0f}MiB, {cap})"
        summaries.append(summary)

        low = name.lower()
        is_nvidia = (
            1
            if (
                "nvidia" in low or "geforce" in low or "rtx" in low or "gtx" in low or "quadro" in low or "tesla" in low
            )
            else 0
        )
        # Highest score wins: NVIDIA discrete > largest free VRAM > largest total VRAM > lowest index.
        score = (is_nvidia, int(free_b), int(total_b), -idx)
        candidates.append((score, idx, name))

    if forced.startswith("cuda:"):
        tail = forced.split(":", 1)[1].strip()
        if tail.isdigit():
            want = int(tail)
            if 0 <= want < count:
                return want, summaries, ""
            _log(f"ignoring out-of-range FREEFALL_QWEN_ASR_DEVICE={forced!r} (count={count})")
        else:
            _log(f"ignoring invalid FREEFALL_QWEN_ASR_DEVICE={forced!r}")

    candidates.sort(key=lambda item: item[0], reverse=True)
    best_idx = candidates[0][1]
    return best_idx, summaries, ""


def _from_pretrained_local(cls, path: Path, kwargs: dict[str, object]):
    """Load Qwen3ASRModel with graceful kwarg compatibility fallback.

    Strips optional kwargs (``attn_implementation``, ``local_files_only``) or
    maps ``dtype`` -> ``torch_dtype`` on ``TypeError`` / unsupported-arg errors
    so a minor API signature difference never triggers an unnecessary CPU fallback.
    """
    current = dict(kwargs)
    while True:
        try:
            return cls.from_pretrained(str(path), **current)
        except (TypeError, ValueError) as exc:
            msg = str(exc).lower()
            if "attn_implementation" in current and (
                "attn_implementation" in msg or "unexpected keyword" in msg or "sdpa" in msg
            ):
                current.pop("attn_implementation", None)
                continue
            if "local_files_only" in current and isinstance(exc, TypeError):
                current.pop("local_files_only", None)
                continue
            if "dtype" in current and "torch_dtype" not in current and isinstance(exc, TypeError) and "dtype" in msg:
                current["torch_dtype"] = current.pop("dtype")
                continue
            raise


def _inspect_model_runtime(model: object, torch_mod, requested_device: str, requested_dtype: str) -> dict[str, object]:
    """Verify the actual post-load parameter device, dtype, attention backend, and VRAM."""
    inner = getattr(model, "model", model)
    devices: set[str] = set()
    dtypes: set[str] = set()
    params_fn = getattr(inner, "parameters", None)
    if callable(params_fn):
        try:
            for p in params_fn():
                dev = getattr(p, "device", None)
                dt = getattr(p, "dtype", None)
                if dev is not None:
                    devices.add(str(dev))
                if dt is not None:
                    dtypes.add(str(dt))
                if len(devices) >= 3 and len(dtypes) >= 3:
                    break
        except Exception:
            pass

    if devices:
        actual_device = "+".join(sorted(devices))
    else:
        raw_dev = getattr(inner, "device", None) or getattr(model, "device", None)
        actual_device = str(raw_dev) if raw_dev is not None else requested_device

    if dtypes:
        actual_dtype = "+".join(sorted(dtypes))
    else:
        raw_dt = getattr(inner, "dtype", None) or getattr(model, "dtype", None)
        actual_dtype = str(raw_dt) if raw_dt is not None else requested_dtype

    cfg = getattr(inner, "config", None)
    attn = str(getattr(cfg, "_attn_implementation", "") or getattr(cfg, "attn_implementation", "") or "default")

    gpu_name = ""
    vram_alloc_mb = 0.0
    vram_res_mb = 0.0
    if "cuda" in actual_device:
        dev_idx = 0
        for part in actual_device.split("+"):
            if part.startswith("cuda:"):
                tail = part.split(":", 1)[1]
                if tail.isdigit():
                    dev_idx = int(tail)
                    break
        try:
            gpu_name = str(torch_mod.cuda.get_device_name(dev_idx))
        except Exception:
            gpu_name = ""
        try:
            vram_alloc_mb = round(torch_mod.cuda.memory_allocated(dev_idx) / (1024 * 1024), 1)
            vram_res_mb = round(torch_mod.cuda.memory_reserved(dev_idx) / (1024 * 1024), 1)
        except Exception:
            pass

    return {
        "device": actual_device,
        "gpu_name": gpu_name,
        "dtype": actual_dtype,
        "attn": attn,
        "vram_allocated_mb": vram_alloc_mb,
        "vram_reserved_mb": vram_res_mb,
    }


def _warmup_cuda_model(model: object, torch_mod) -> float:
    """Run one short silent transcription to JIT-compile CUDA/SDPA kernels during preload."""
    t0 = time.perf_counter()
    fd, tmp = tempfile.mkstemp(prefix="freefall-qwen3-warmup-", suffix=".wav")
    os.close(fd)
    wav_path = Path(tmp)
    try:
        n_samples = int(_WARMUP_RATE * _WARMUP_SECONDS)
        with wave.open(str(wav_path), "wb") as wf:
            wf.setnchannels(1)
            wf.setsampwidth(2)
            wf.setframerate(_WARMUP_RATE)
            wf.writeframes(b"\x00\x00" * n_samples)
        infer_ctx = torch_mod.inference_mode() if hasattr(torch_mod, "inference_mode") else contextlib.nullcontext()
        with infer_ctx:
            model.transcribe(audio=str(wav_path), language=None)
        if hasattr(torch_mod, "cuda") and hasattr(torch_mod.cuda, "synchronize"):
            torch_mod.cuda.synchronize()
    except Exception as exc:
        _log(f"CUDA warmup skipped ({type(exc).__name__}: {exc})")
        return 0.0
    finally:
        wav_path.unlink(missing_ok=True)
    return round((time.perf_counter() - t0) * 1000.0, 1)


def _load_model(model_dir: str) -> tuple[object, dict[str, object], object]:
    path = Path(model_dir)
    if not path.is_dir():
        raise FileNotFoundError(f"Qwen3-ASR model folder not found: {model_dir}")
    # Keep transformers/HF strictly offline during local inference.
    os.environ["HF_HUB_OFFLINE"] = "1"
    os.environ["TRANSFORMERS_OFFLINE"] = "1"
    # Deterministic PCIe GPU ordering on multi-GPU systems.
    os.environ.setdefault("CUDA_DEVICE_ORDER", "PCI_BUS_ID")

    t0 = time.perf_counter()
    import torch
    from qwen_asr import Qwen3ASRModel

    torch_ver = str(getattr(torch, "__version__", "unknown"))
    cuda_ver = str(getattr(getattr(torch, "version", None), "cuda", None) or "none")
    cuda_idx, cuda_devices, cuda_unavail_reason = _select_cuda_device(torch)
    cuda_avail = cuda_idx is not None
    fallback_reason = cuda_unavail_reason

    base_kwargs: dict[str, object] = {
        "max_inference_batch_size": 1,
        "max_new_tokens": DEFAULT_MAX_NEW_TOKENS,
        "local_files_only": True,
    }

    model = None
    requested_device = "cpu"
    requested_dtype = str(torch.float32)

    if cuda_idx is not None:
        target_dev = f"cuda:{cuda_idx}"
        try:
            torch.cuda.set_device(cuda_idx)
        except Exception:
            pass
        try:
            bf16_ok = bool(torch.cuda.is_bf16_supported())
        except Exception:
            bf16_ok = False
        dtype = torch.bfloat16 if bf16_ok else torch.float16
        requested_device = target_dev
        requested_dtype = str(dtype)
        try:
            model = _from_pretrained_local(
                Qwen3ASRModel,
                path,
                {
                    **base_kwargs,
                    "dtype": dtype,
                    "device_map": target_dev,
                    "attn_implementation": "sdpa",
                },
            )
        except Exception as exc:
            # Fall back to CPU automatically on CUDA OOM / unsupported GPU kernels,
            # while preserving the exact reason so brain.log surfaces it clearly.
            fallback_reason = f"{type(exc).__name__}: {exc}"
            _log(f"CUDA load on {target_dev} failed ({fallback_reason}), falling back to CPU")
            try:
                torch.cuda.empty_cache()
            except Exception:
                pass

    if model is None:
        requested_device = "cpu"
        requested_dtype = str(torch.float32)
        model = _from_pretrained_local(
            Qwen3ASRModel,
            path,
            {**base_kwargs, "dtype": torch.float32, "device_map": "cpu"},
        )

    load_ms = round((time.perf_counter() - t0) * 1000.0, 1)
    runtime = _inspect_model_runtime(model, torch, requested_device, requested_dtype)
    warmup_ms = 0.0
    if str(runtime.get("device", "")).startswith("cuda"):
        warmup_ms = _warmup_cuda_model(model, torch)
        # Re-read VRAM after warmup to reflect steady-state GPU memory footprint.
        runtime = _inspect_model_runtime(model, torch, requested_device, requested_dtype)

    info: dict[str, object] = {
        **runtime,
        "torch_version": torch_ver,
        "cuda_version": cuda_ver,
        "cuda_available": cuda_avail,
        "cuda_devices": cuda_devices,
        "load_ms": load_ms,
        "warmup_ms": warmup_ms,
        "fallback_reason": fallback_reason,
    }
    return model, info, torch


def main() -> int:
    if isinstance(sys.stdin, io.TextIOWrapper):
        sys.stdin.reconfigure(encoding="utf-8", errors="replace")
    sys.stdout.flush()
    # Reserve real stdout exclusively for JSON protocol frames; route any library
    # print output from torch/transformers to stderr so it never corrupts JSON.
    proto_fd = os.dup(sys.stdout.fileno())
    os.dup2(sys.stderr.fileno(), sys.stdout.fileno())
    proto_out = os.fdopen(proto_fd, "w", encoding="utf-8", buffering=1)
    model = None
    supports_context = False
    torch_mod = None
    runtime_info: dict[str, object] = {}
    loaded_dir = ""

    try:
        for raw_line in sys.stdin:
            line = raw_line.strip()
            if not line:
                continue
            try:
                req = json.loads(line)
            except ValueError as exc:
                _emit(proto_out, {"ok": False, "error": f"invalid request JSON: {exc}"})
                continue
            if not isinstance(req, dict):
                _emit(proto_out, {"ok": False, "error": "request must be a JSON object"})
                continue
            cmd = req.get("cmd")
            if cmd == "quit":
                _emit(proto_out, {"ok": True})
                return 0
            if cmd == "load":
                target = str(req.get("model_dir") or "").strip()
                if not target:
                    _emit(proto_out, {"ok": False, "error": "missing model_dir"})
                    continue
                try:
                    if model is None or loaded_dir != target:
                        model, runtime_info, torch_mod = _load_model(target)
                        loaded_dir = target
                        try:
                            sig = inspect.signature(model.transcribe)
                            supports_context = "context" in sig.parameters or any(
                                p.kind == inspect.Parameter.VAR_KEYWORD for p in sig.parameters.values()
                            )
                        except (TypeError, ValueError):
                            supports_context = False
                    _emit(proto_out, {"ok": True, **runtime_info})
                except Exception as exc:
                    err_text = f"{type(exc).__name__}: {exc}"
                    low = err_text.lower()
                    is_cuda = "cuda" in low or "cublas" in low or "cudnn" in low
                    is_oom = "out of memory" in low
                    fatal = is_cuda and not is_oom
                    if (
                        is_cuda
                        and torch_mod is not None
                        and hasattr(torch_mod, "cuda")
                        and hasattr(torch_mod.cuda, "empty_cache")
                    ):
                        try:
                            torch_mod.cuda.empty_cache()
                        except Exception:
                            fatal = True
                    _emit(proto_out, {"ok": False, "error": err_text, "fatal": fatal})
                    if fatal:
                        return 1
                continue
            if cmd == "transcribe":
                if model is None:
                    _emit(proto_out, {"ok": False, "error": "model is not loaded"})
                    continue
                wav_path = str(req.get("wav_path") or "").strip()
                language = str(req.get("language") or "").strip() or None
                context = str(req.get("context") or "").strip()
                raw_max_tok = req.get("max_new_tokens")
                req_max_tokens = (
                    max(16, min(DEFAULT_MAX_NEW_TOKENS, int(raw_max_tok)))
                    if isinstance(raw_max_tok, int) and not isinstance(raw_max_tok, bool) and raw_max_tok > 0
                    else None
                )
                if not wav_path or not Path(wav_path).is_file():
                    _emit(proto_out, {"ok": False, "error": "audio clip not found"})
                    continue
                try:
                    audio_s = round(_wav_duration_seconds(wav_path), 3)
                    t0 = time.perf_counter()
                    infer_ctx = (
                        torch_mod.inference_mode()
                        if torch_mod is not None and hasattr(torch_mod, "inference_mode")
                        else contextlib.nullcontext()
                    )
                    call_kwargs: dict[str, object] = {"audio": wav_path, "language": language}
                    if context and supports_context:
                        call_kwargs["context"] = context
                    prev_max_tokens = getattr(model, "max_new_tokens", None)
                    changed_max_tokens = (
                        req_max_tokens is not None
                        and isinstance(prev_max_tokens, int)
                        and prev_max_tokens != req_max_tokens
                    )
                    if changed_max_tokens:
                        try:
                            model.max_new_tokens = req_max_tokens
                        except Exception:
                            changed_max_tokens = False
                    gen_cfg = getattr(getattr(model, "model", None), "generation_config", None)
                    has_gen_attr = gen_cfg is not None and hasattr(gen_cfg, "max_new_tokens")
                    prev_gen_max = getattr(gen_cfg, "max_new_tokens", None) if has_gen_attr else None
                    changed_gen_max = (
                        req_max_tokens is not None
                        and has_gen_attr
                        and (prev_gen_max is None or isinstance(prev_gen_max, int))
                        and prev_gen_max != req_max_tokens
                    )
                    if changed_gen_max:
                        try:
                            gen_cfg.max_new_tokens = req_max_tokens
                        except Exception:
                            changed_gen_max = False
                    try:
                        with infer_ctx:
                            try:
                                result = model.transcribe(**call_kwargs)
                            except TypeError as exc:
                                if "context" in call_kwargs:
                                    _log(f"transcribe(context=...) unsupported ({exc}); retrying without context")
                                    supports_context = False
                                    call_kwargs.pop("context", None)
                                    result = model.transcribe(**call_kwargs)
                                else:
                                    raise
                    finally:
                        if changed_gen_max:
                            try:
                                gen_cfg.max_new_tokens = prev_gen_max
                            except Exception:
                                pass
                        if changed_max_tokens:
                            try:
                                model.max_new_tokens = prev_max_tokens
                            except Exception:
                                pass
                    if (
                        torch_mod is not None
                        and str(runtime_info.get("device", "")).startswith("cuda")
                        and hasattr(torch_mod, "cuda")
                        and hasattr(torch_mod.cuda, "synchronize")
                    ):
                        torch_mod.cuda.synchronize()
                    transcribe_ms = round((time.perf_counter() - t0) * 1000.0, 1)
                    reply: dict[str, object] = {
                        "ok": True,
                        "text": _extract_text(result),
                        "device": runtime_info.get("device", "unknown"),
                        "transcribe_ms": transcribe_ms,
                        "audio_s": audio_s,
                    }
                    _emit(proto_out, reply)
                except Exception as exc:
                    err_text = f"{type(exc).__name__}: {exc}"
                    low = err_text.lower()
                    is_cuda = "cuda" in low or "cublas" in low or "cudnn" in low
                    is_oom = "out of memory" in low
                    fatal = is_cuda and not is_oom
                    if (
                        is_cuda
                        and torch_mod is not None
                        and hasattr(torch_mod, "cuda")
                        and hasattr(torch_mod.cuda, "empty_cache")
                    ):
                        try:
                            torch_mod.cuda.empty_cache()
                        except Exception:
                            fatal = True
                    _emit(proto_out, {"ok": False, "error": err_text, "fatal": fatal})
                    if fatal:
                        return 1
                continue
            _emit(proto_out, {"ok": False, "error": f"unknown command: {cmd!r}"})
        return 0
    finally:
        try:
            proto_out.close()
        except OSError:
            pass


if __name__ == "__main__":
    raise SystemExit(main())
