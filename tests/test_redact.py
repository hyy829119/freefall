"""Provider failures that echo a credential never show it.

Every key here is synthetic. Bodies mimic gateways that echo the request back:
JSON messages, plain-text bodies, query strings and auth headers.
"""

import asyncio
import json

import httpx
import pytest

from freefall.config import Config
from freefall.providers import _http, get_provider
from freefall.providers.base import Message, ProviderError
from freefall.redact import MARK, redact
from freefall.types import Frame

OR_KEY = "sk-or-v1-" + "0a" * 16  # synthetic keys, built at runtime
ODD_KEY = "zz9plural-z-alpha-synthetic-777"  # no known shape: only caught as a configured value
GOOGLE_KEY = "AIza" + "S" * 35


@pytest.fixture
def keys(monkeypatch):
    for name in ("OPENAI_API_KEY", "ANTHROPIC_API_KEY", "CLAUDE_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv("OPENROUTER_API_KEY", OR_KEY)
    monkeypatch.setenv("OPENAI_COMPATIBLE_API_KEY", ODD_KEY)


@pytest.fixture
def mock(monkeypatch):
    def install(handler):
        c = httpx.AsyncClient(transport=httpx.MockTransport(handler))
        monkeypatch.setattr(_http, "client", lambda base_url="": c)

    return install


def fail_with(provider):
    async def go():
        return [c async for c in provider.stream([Message("user", "hi")], images=(Frame(b"j", 4, 2, 0.0),))]

    with pytest.raises(ProviderError) as e:
        asyncio.run(go())
    return str(e.value)


def test_json_message_echoing_the_key_is_scrubbed(keys, mock):
    body = {"error": {"message": f"Invalid API key: {OR_KEY}", "code": 401}, "user_id": "u_123"}
    mock(lambda r: httpx.Response(401, json=body))
    msg = fail_with(get_provider("openrouter:x/y", Config()))
    assert OR_KEY not in msg and "sk-or" not in msg and "u_123" not in msg
    assert "HTTP 401" in msg and "Invalid API key" in msg and MARK in msg


def test_plain_text_body_echoing_headers_and_query_is_scrubbed(keys, mock):
    body = (
        f"502 Bad Gateway\nGET /v1/chat?key={GOOGLE_KEY}&alt=sse\n"
        f"Authorization: Bearer {OR_KEY}\nx-api-key: {ODD_KEY}\n"
    )
    mock(lambda r: httpx.Response(502, content=body.encode(), headers={"content-type": "text/plain"}))
    msg = fail_with(get_provider("openrouter:x/y", Config()))
    for secret in (OR_KEY, ODD_KEY, GOOGLE_KEY):
        assert secret not in msg
    assert "HTTP 502" in msg and "502 Bad Gateway" in msg and "alt=sse" in msg
    assert "Bearer [redacted]" in msg and "key=[redacted]" in msg


def test_configured_value_without_a_known_shape_is_scrubbed(keys, mock):
    mock(lambda r: httpx.Response(400, json={"error": {"message": f"bad token {ODD_KEY}", "type": "auth_error"}}))
    msg = fail_with(get_provider("openrouter:x/y", Config()))
    assert ODD_KEY not in msg and "bad token" in msg


def test_key_at_the_cut_off_is_not_left_half_visible(keys):
    body = json.dumps({"error": {"message": "x" * 380 + OR_KEY}}).encode()
    text = _http._safe_error_text(body)
    assert len(text) <= 400 and "sk-or" not in text and OR_KEY[:12] not in text


def test_stream_error_event_is_scrubbed(keys, mock):
    events = f"data: {json.dumps({'error': {'message': 'upstream said ' + OR_KEY}})}\n\n"
    mock(lambda r: httpx.Response(200, content=events.encode(), headers={"content-type": "text/event-stream"}))
    msg = fail_with(get_provider("openrouter:x/y", Config()))
    assert OR_KEY not in msg and "upstream said" in msg


def test_error_codes_survive(keys):
    assert (
        _http._safe_error_text(json.dumps({"error": {"message": "quota", "code": "rate_limited"}}).encode())
        == "quota (rate_limited)"
    )
    assert (
        _http._safe_error_text(b'[{"error": {"message": "model not found", "status": "NOT_FOUND"}}]')
        == "model not found (NOT_FOUND)"
    )


def test_redact_shapes_and_custom_key_env(monkeypatch):
    monkeypatch.setenv("MY_CLAUDE", "plain-value-without-shape-42")
    cfg = Config()
    cfg.set_key_env("anthropic", "MY_CLAUDE")  # --key-env anthropic=MY_CLAUDE
    body = {"api_key": "ab" * 6, "note": "plain-value-without-shape-42 " + "sk-ant-api03-" + "a" * 8}
    out = redact(json.dumps(body))
    assert "ab" * 6 not in out and "plain-value-without-shape-42" not in out and "sk-ant" not in out
    assert '"note"' in out
    # ordinary words and short values stay
    assert redact("model not found (404), retry later") == "model not found (404), retry later"
    assert redact("Bearer") == "Bearer"


def test_provider_error_scrubs_its_own_message(keys):
    assert OR_KEY not in str(ProviderError(f"boom {OR_KEY}"))


@pytest.mark.parametrize("scheme", ["ApiKey", "Token", "OAuth", "Digest"])
def test_authorization_other_schemes_scrub_the_token_not_the_scheme(scheme):
    # Compat gateways echo headers back with schemes other than Bearer/Basic.
    # The scrubber must not eat the scheme word and leave the token plain.
    token = "abcdef" + "1234567890" + "secret"  # synthetic, built at runtime
    out = redact(f"upstream said Authorization: {scheme} {token} (401)")
    assert token not in out
    assert f"{scheme} {MARK}" in out


def test_jwt_is_scrubbed():
    # Synthetic three-segment shape, assembled at runtime (like the keys above)
    # so no literal token-shaped string sits in the source for secret scanners.
    jwt = ".".join(
        [
            "eyJ" + "hbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
            "eyJ" + "zdWIiOiJ0ZXN0LXN1YmplY3QifQ",
            "dGVzdHNpZ25hdHVyZWR1bW15",
        ]
    )
    out = redact(f"token rejected: {jwt} retry later")
    assert jwt not in out
    assert "token rejected:" in out and "retry later" in out


def test_longest_extra_secret_wins_over_its_prefix():
    long = "secret" + "1234567890"  # synthetic, built at runtime
    out = redact(f"a {long} b", extra=[long[:9], long])
    assert long not in out
    assert "4567890" not in out
    assert out == f"a {MARK} b"


@pytest.mark.parametrize("scheme", ["CustomScheme", "Foo", "x"])
def test_unknown_authorization_scheme_never_leaves_its_token(scheme):
    # A scheme the scrubber does not know cannot be told apart from the token,
    # so nothing of the value may survive (a long scheme used to be eaten
    # itself, leaving the token plain).
    token = "abcdef" + "1234567890" + "secret"  # synthetic, built at runtime
    out = redact(f"upstream said Authorization: {scheme} {token} (401)")
    assert token not in out
    assert MARK in out


FAKE_PASS = "-".join(["synthetic", "proxy", "pass"])  # built at runtime, not a literal credential


@pytest.mark.parametrize(
    "text, kept",
    [
        (f"InvalidProxy: socks5h://user:ab/{FAKE_PASS}@127.0.0.1:9", "socks5h://[redacted]@127.0.0.1:9"),
        (
            f"cannot connect to http://u:p@ss/{FAKE_PASS}@proxy.example:3128 now",
            "http://[redacted]@proxy.example:3128 now",
        ),
        ("https://api.example/v1/models is fine", "https://api.example/v1/models is fine"),
    ],
)
def test_url_credentials_are_scrubbed_whatever_the_password_holds(text, kept):
    out = redact(text)
    assert kept in out and FAKE_PASS not in out


def test_proxy_passwords_in_use_are_scrubbed_anywhere(monkeypatch):
    # A password from the proxy setting is hidden even outside a URL, raw or
    # percent-decoded; nothing needs to pass it in as extra.
    # Built at runtime from parts, so no literal looks like a credential.
    head, tail = "synthetic", "proxy-pass"
    raw, encoded = f"{head}/{tail}", f"{head}%2F{tail}"
    monkeypatch.setenv("SOCKS_PROXY", "socks5://user:" + encoded + "@127.0.0.1:9")
    out = redact(f"auth failed: {raw} and {encoded}")
    assert tail not in out and out.count(MARK) == 2


def test_short_proxy_password_and_extra_are_scrubbed_outside_urls(monkeypatch):
    # Public #2074: proxy passwords shorter than _MIN_SECRET_LEN (8) and
    # explicit `extra` values must still be scrubbed outside URL form, without
    # corrupting existing "[redacted]" markers when a secret is a substring of MARK.
    pw = "ab" + "c123"
    monkeypatch.setenv("HTTPS_PROXY", f"http://user:{pw}@127.0.0.1:3128")
    out = redact(f"proxy auth failed for password {pw} retry")
    assert pw not in out
    assert out == f"proxy auth failed for password {MARK} retry"

    # Percent-encoded short password (decoded is 4 chars, encoded is 6 chars).
    enc_pw = "p" + "%2F" + "12"
    dec_pw = "p/12"
    monkeypatch.setenv("HTTPS_PROXY", f"http://user:{enc_pw}@127.0.0.1:3128")
    out2 = redact(f"url http://user:{enc_pw}@127.0.0.1:3128 body {dec_pw} {enc_pw}")
    assert dec_pw not in out2 and enc_pw not in out2
    assert out2 == f"url http://{MARK}@127.0.0.1:3128 body {MARK} {MARK}"

    # Short explicit extra that is a substring of MARK must not double-redact MARK.
    out3 = redact("fail red and http://u:red@127.0.0.1:3128", extra=("red",))
    assert out3 == f"fail {MARK} and http://{MARK}@127.0.0.1:3128"

    # Empty extra must be ignored and leave plain text untouched.
    assert redact("plain message", extra=("",)) == "plain message"


@pytest.mark.parametrize(
    "unit", ["http://a/", "://", "a@", "http://u:p@h/", "gh" + "p_", "py" + "pi-", "AK" + "IA", "dckr" + "_pat_"]
)
def test_redact_stays_fast_on_long_text_without_spaces(unit):
    # A provider can return a huge error body; the URL scrub must stay linear.
    import time

    # Best of three, as in the other timing tests, so one stall of a busy
    # runner does not fail it; a non-linear scrub is slow every time.
    text = unit * (200_000 // len(unit))
    took = []
    for _ in range(3):
        start = time.perf_counter()
        out = redact(text)
        took.append(time.perf_counter() - start)
    assert min(took) < 0.2, took
    assert len(out) <= len(text)


def test_redact_scans_only_the_first_64_kb():
    from freefall.redact import MAX_SCAN

    out = redact("x" * MAX_SCAN + "tail")
    assert len(out) == MAX_SCAN and "tail" not in out


def test_ollama_api_key_is_scrubbed_from_provider_errors(mock, monkeypatch):
    # public #1276, #1283: a gateway that echoes the Ollama key back.
    odd_ollama = "-".join(["zz9ollama", "synthetic", "777"])
    monkeypatch.setenv("OLLAMA_API_KEY", odd_ollama)
    mock(lambda r: httpx.Response(401, json={"error": {"message": f"bad key {odd_ollama}"}}))
    err = fail_with(get_provider("ollama:llava", Config()))
    assert odd_ollama not in err and MARK in err


# Synthetic tokens with distinctive vendor prefixes. Each is assembled at
# runtime from a prefix and filler, so no token-shaped literal sits in the
# source for secret scanners.
_A, _D = "Ab3" * 30, "7" * 30
PREFIXED_TOKENS = {
    "github classic": "gh" + "p_" + _A[:36],
    "github oauth": "gh" + "o_" + _A[:36],
    "github server": "gh" + "s_" + _A[:36],
    "github fine-grained": "github" + "_pat_" + _A[:22] + "_" + _A[:59],
    "google oauth secret": "GOC" + "SPX-" + _A[:28],
    "aws access key id": "AK" + "IA" + ("Q" + _D)[:16],
    "aws temporary key id": "AS" + "IA" + ("Q" + _D)[:16],
    "gitlab": "gl" + "pat-" + _A[:20],
    "npm": "np" + "m_" + _A[:36],
    "pypi": "py" + "pi-" + "AgE" + _A[:60],
    "docker pat": "dckr" + "_pat_" + _A[:27],
    "docker oat": "dckr" + "_oat_" + _A[:32],
}


@pytest.mark.parametrize("token", PREFIXED_TOKENS.values(), ids=PREFIXED_TOKENS.keys())
def test_distinctive_credential_prefixes_are_scrubbed(token):
    out = redact(f"upstream rejected credential {token} (401 Unauthorized)")
    assert token not in out
    assert out == f"upstream rejected credential {MARK} (401 Unauthorized)"


@pytest.mark.parametrize(
    "text",
    [
        "run npm install, then npm_config_cache is used",
        "pip install from pypi or pypi-server or pypi-attestations",
        "docker pull failed; dckr_ is not a token",
        "AKIA is a prefix and AKIA123 is too short",
        "ghp_short and gho_ and github_pat_ alone",
        "GOCSPX- with nothing after it",
        "glpat- prefix only",
        "see https://example.com/path?x=1 and http://localhost:8080/",
    ],
)
def test_ordinary_text_near_credential_prefixes_is_untouched(text):
    assert redact(text) == text


@pytest.mark.parametrize(
    "text, expected",
    [
        ("redis://:" + "pw-" + "synthetic" + "@cache.example:6379/0", f"redis://{MARK}@cache.example:6379/0"),
        ("https://user:" + "p@" + "ss-synthetic" + "@example.com/path", f"https://{MARK}@example.com/path"),
    ],
)
def test_url_password_edge_cases(text, expected):
    assert redact(f"connect failed: {text}") == f"connect failed: {expected}"
