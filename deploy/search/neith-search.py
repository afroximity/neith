#!/usr/bin/env python3
"""Neith search and fetch service: web search and readable page text for the core over a Unix
socket (ADR 017, spec docs/tasks/capabilities-batch1.md interface 3).

Protocol: one newline-delimited JSON request per connection.
  Search: {"op": "search", "q": "...", "n": 5, "lang": "tr"}
       -> {"ok", "results": [{"title", "url", "snippet", "engine"}], "backend", "error"}
  Fetch:  {"op": "fetch", "url": "https://...", "max_chars": 4000}
       -> {"ok", "url", "title", "text", "fetched_at", "truncated", "error"}
  Health: {"op": "health"} -> {"ok", "backend", "backends", "error"}
  Every request may carry an "id" string, echoed back.

Search backends (pluggable, NEITH_SEARCH_BACKEND, fallback order NEITH_SEARCH_FALLBACK):
  searxng   the self-hosted SearXNG container of this Compose project (JSON API, no key).
  http-api  any HTTP search API described by configuration: URL template, optional JSON body
            template and headers, a dotted path to the result list and the field names.

Fetch: http/https only; every hop (redirects included) is resolved and rejected unless every
address is globally routable (no private, loopback, link-local, CGNAT, multicast, reserved or
LAN 10.10.10.0/24 addresses) and the port is allowed; the connection goes to the vetted
address, so DNS cannot change between check and use. robots.txt is honoured (RFC 9309).
Content types: HTML, XHTML and plain text. Size and time caps. Readable text comes from a
standard-library extractor (boilerplate tags and link-heavy blocks dropped, <article>/<main>
preferred).

Rules: queries, URLs, hosts, titles and page text are never logged; logs carry the operation,
counts, sizes, durations, backend names and error codes only.

Usage:
  neith-search.py serve [--socket PATH]            (settings from NEITH_SEARCH_* env)
  neith-search.py search --socket PATH --q TEXT [--n 5] [--lang tr] [--show]
  neith-search.py fetch --socket PATH --url URL [--max-chars 4000] [--show]
  neith-search.py health --socket PATH
"""

import argparse
import datetime
import html
import html.parser
import http.client
import ipaddress
import json
import os
import re
import signal
import socket
import socketserver
import ssl
import stat
import sys
import threading
import time
import urllib.parse
import urllib.robotparser
import zlib

MAX_REQUEST_BYTES = 8 * 1024
REQUEST_READ_TIMEOUT_S = 5.0
MAX_QUERY_CHARS = 400
MAX_URL_CHARS = 2048
DEFAULT_N, MAX_N = 5, 10
DEFAULT_MAX_CHARS, MIN_MAX_CHARS, MAX_MAX_CHARS = 4000, 200, 20_000
MAX_TITLE_CHARS, MAX_SNIPPET_CHARS = 300, 500
API_MAX_RESPONSE_BYTES = 2 * 1024 * 1024
ROBOTS_MAX_BYTES = 512 * 1024
ROBOTS_TTL_S = 3600
ROBOTS_CACHE_MAX = 256
MAX_REDIRECTS = 5
MAX_CONCURRENT = 8
USER_AGENT = "Neith/1.0 (personal single-user assistant)"
ROBOTS_AGENT = "neith"

SEARCH_ERRORS = ("invalid", "timeout", "backend_unavailable", "failed", "busy")
FETCH_ERRORS = ("invalid", "blocked", "disallowed", "unsupported_type", "not_found",
                "http_error", "timeout", "unreachable", "failed", "busy")
BACKEND_NAMES = ("searxng", "http-api")
CONTENT_TYPES = ("text/html", "application/xhtml+xml", "text/plain")
LANG = re.compile(r"^[a-z]{2,3}(-[A-Za-z]{2})?$|^auto$")
REQUEST_ID = re.compile(r"^[A-Za-z0-9._:-]{1,128}$")
DEFAULT_DENY = ("10.10.10.0/24",)


def log(**fields):
    """One JSON line on stderr. Callers pass metadata only, never queries, URLs or text."""
    fields = {"ts": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), **fields}
    print(json.dumps(fields, ensure_ascii=True), file=sys.stderr, flush=True)


class Fail(Exception):
    """A request-level failure; args[0] is the error code."""

    @property
    def code(self):
        return self.args[0]


def now_iso():
    return datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds")


def clean(text, limit):
    text = re.sub(r"\s+", " ", html.unescape(str(text or ""))).strip()
    text = re.sub(r"<[^>]{0,200}>", "", text)  # snippets sometimes carry <b> highlights
    return text[:limit]


# ---------------------------------------------------------------------------------------------
# Plain HTTP client for the configured (trusted) search backends


def http_json(url, timeout, method="GET", body=None, headers=None):
    """Request to a configured backend URL (no SSRF guard: the operator chose it). Returns
    (status, parsed JSON or None). Raises Fail('timeout') / Fail('backend_unavailable')."""
    parts = urllib.parse.urlsplit(url)
    if parts.scheme not in ("http", "https") or not parts.hostname:
        raise Fail("backend_unavailable")
    cls = http.client.HTTPSConnection if parts.scheme == "https" else http.client.HTTPConnection
    conn = cls(parts.hostname, parts.port, timeout=timeout)
    path = urllib.parse.urlunsplit(("", "", parts.path or "/", parts.query, ""))
    hdrs = {"User-Agent": USER_AGENT, "Accept": "application/json",
            "Accept-Encoding": "identity", **(headers or {})}
    if body is not None:
        hdrs.setdefault("Content-Type", "application/json")
    try:
        conn.request(method, path, body=body, headers=hdrs)
        resp = conn.getresponse()
        data = resp.read(API_MAX_RESPONSE_BYTES + 1)
        status = resp.status
    except socket.timeout:
        raise Fail("timeout") from None
    except (OSError, http.client.HTTPException):
        raise Fail("backend_unavailable") from None
    finally:
        conn.close()
    if len(data) > API_MAX_RESPONSE_BYTES:
        return status, None
    try:
        return status, json.loads(data.decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        return status, None


def status_error(status):
    """Maps a backend HTTP status to an error code, or None for success."""
    if 200 <= status < 300:
        return None
    if status in (401, 403, 404, 408, 429) or status >= 500:
        return "backend_unavailable"
    return "failed"


def json_path(obj, path):
    """Follows a dotted path ('web.results', 'data.0.items'); empty path = the object."""
    for part in [p for p in (path or "").split(".") if p]:
        if isinstance(obj, list) and part.isdigit():
            idx = int(part)
            obj = obj[idx] if idx < len(obj) else None
        elif isinstance(obj, dict):
            obj = obj.get(part)
        else:
            return None
    return obj


def normalize_results(items, n, engine_default, fields=None):
    fields = fields or {"title": "title", "url": "url", "snippet": "content", "engine": "engine"}
    out, seen = [], set()
    for item in items if isinstance(items, list) else []:
        if not isinstance(item, dict):
            continue
        url = json_path(item, fields.get("url", "url"))
        if not isinstance(url, str) or len(url) > MAX_URL_CHARS:
            continue
        parts = urllib.parse.urlsplit(url.strip())
        if parts.scheme not in ("http", "https") or not parts.hostname:
            continue
        url = url.strip()
        if url in seen:
            continue
        seen.add(url)
        engine = json_path(item, fields["engine"]) if fields.get("engine") else None
        out.append({"title": clean(json_path(item, fields.get("title", "title")),
                                   MAX_TITLE_CHARS),
                    "url": url,
                    "snippet": clean(json_path(item, fields.get("snippet", "snippet")),
                                     MAX_SNIPPET_CHARS),
                    "engine": clean(engine, 40) if isinstance(engine, str) and engine
                    else engine_default})
        if len(out) >= n:
            break
    return out


class SearxngBackend:
    name = "searxng"

    def __init__(self, cfg):
        self.base = (cfg.searxng_url or "").rstrip("/")
        self.cfg = cfg

    def search(self, q, n, lang, deadline):
        if not self.base:
            raise Fail("backend_unavailable")
        params = {"q": q, "format": "json", "pageno": "1"}
        if lang and lang != "auto":
            params["language"] = lang
        timeout = max(0.5, deadline - time.monotonic())
        status, data = http_json(f"{self.base}/search?{urllib.parse.urlencode(params)}",
                                 timeout)
        err = status_error(status)
        if err:
            raise Fail(err)
        if not isinstance(data, dict):
            raise Fail("failed")
        results = normalize_results(data.get("results"), n, self.name)
        if not results and data.get("unresponsive_engines"):
            # Every engine failed (blocked, rate limited): let a fallback answer.
            raise Fail("backend_unavailable")
        return results

    def health(self):
        if not self.base:
            return False, "not_configured"
        try:
            status, _ = http_json(f"{self.base}/healthz", 3.0)
        except Fail as err:
            return False, err.code
        return (True, None) if status == 200 else (False, "backend_unavailable")


class HttpApiBackend:
    """Any JSON search API described by configuration. Placeholders {q}, {n}, {lang}, {key}
    are URL-encoded in the URL template and JSON-escaped in the body template; {key} in header
    values is the API key read from the variable named by NEITH_SEARCH_API_KEY_ENV."""

    name = "http-api"

    def __init__(self, cfg):
        self.cfg = cfg

    def _key(self):
        return os.environ.get(self.cfg.http_api_key_env or "", "")

    def search(self, q, n, lang, deadline):
        cfg = self.cfg
        if not cfg.http_url:
            raise Fail("backend_unavailable")
        lang = "" if lang in (None, "auto") else lang
        values = {"q": q, "n": str(n), "lang": lang, "key": self._key()}
        url = re.sub(r"\{(q|n|lang|key)\}",
                     lambda m: urllib.parse.quote(values[m.group(1)], safe=""), cfg.http_url)
        body = None
        if cfg.http_body:
            body = re.sub(r"\{(q|n|lang|key)\}",
                          lambda m: json.dumps(values[m.group(1)], ensure_ascii=False)[1:-1],
                          cfg.http_body).encode("utf-8")
        headers = {k: str(v).replace("{key}", values["key"])
                   for k, v in (cfg.http_headers or {}).items()}
        timeout = max(0.5, deadline - time.monotonic())
        status, data = http_json(url, timeout, method="POST" if body is not None else "GET",
                                 body=body, headers=headers)
        err = status_error(status)
        if err:
            raise Fail(err)
        items = json_path(data, cfg.http_results)
        if not isinstance(items, list):
            raise Fail("failed")
        fields = {"title": "title", "url": "url", "snippet": "snippet", "engine": None,
                  **(cfg.http_fields or {})}
        return normalize_results(items, n, cfg.http_name or self.name, fields)

    def health(self):
        # No request: a health probe must not spend a metered API's quota.
        return (True, None) if self.cfg.http_url else (False, "not_configured")


def make_backend(name, cfg):
    return {"searxng": SearxngBackend, "http-api": HttpApiBackend}[name](cfg)


# ---------------------------------------------------------------------------------------------
# Guarded fetch


def address_allowed(ip, cfg):
    """True when ip may be fetched: globally routable and not in a denied range. The
    allow list exists for in-process tests only (never set from the environment)."""
    ip = ipaddress.ip_address(ip)
    if isinstance(ip, ipaddress.IPv6Address) and ip.ipv4_mapped:
        ip = ip.ipv4_mapped
    if any(ip in net for net in cfg.fetch_allow):
        return True
    if any(ip in net for net in cfg.fetch_deny):
        return False
    return ip.is_global and not ip.is_multicast


def check_url(url, cfg):
    """Validates scheme, host and port; returns the split URL or raises Fail."""
    if not isinstance(url, str) or not url or len(url) > MAX_URL_CHARS:
        raise Fail("invalid")
    parts = urllib.parse.urlsplit(url.strip())
    if parts.scheme not in ("http", "https"):
        raise Fail("invalid")
    try:
        host, port = parts.hostname, parts.port
    except ValueError:
        raise Fail("invalid") from None
    if not host or parts.username is not None or parts.password is not None:
        raise Fail("invalid")
    port = port or (443 if parts.scheme == "https" else 80)
    if cfg.fetch_ports is not None and port not in cfg.fetch_ports:
        raise Fail("blocked")
    return parts, host, port


def resolve(host, port, cfg):
    """All addresses of host; raises Fail('blocked') if any is not allowed (a name that mixes
    public and private records is refused) and Fail('unreachable') if it does not resolve."""
    try:
        literal = ipaddress.ip_address(host)
    except ValueError:
        literal = None
    if literal is not None:
        if not address_allowed(literal, cfg):
            raise Fail("blocked")
        return [str(literal)]
    try:
        infos = cfg.resolver(host, port, type=socket.SOCK_STREAM)
    except (socket.gaierror, UnicodeError, OSError):
        raise Fail("unreachable") from None
    addrs = []
    for info in infos:
        addr = info[4][0].split("%", 1)[0]
        if addr not in addrs:
            addrs.append(addr)
    if not addrs:
        raise Fail("unreachable")
    for addr in addrs:
        try:
            if not address_allowed(addr, cfg):
                raise Fail("blocked")
        except ValueError:
            raise Fail("blocked") from None
    return addrs


class PinnedHTTPConnection(http.client.HTTPConnection):
    def __init__(self, host, port, ip, timeout):
        super().__init__(host, port, timeout=timeout)
        self._ip = ip

    def connect(self):
        self.sock = socket.create_connection((self._ip, self.port), self.timeout)


class PinnedHTTPSConnection(http.client.HTTPSConnection):
    def __init__(self, host, port, ip, timeout, context):
        super().__init__(host, port, timeout=timeout, context=context)
        self._ip = ip

    def connect(self):
        sock = socket.create_connection((self._ip, self.port), self.timeout)
        self.sock = self._context.wrap_socket(sock, server_hostname=self.host)


def _remaining(deadline):
    left = deadline - time.monotonic()
    if left <= 0:
        raise Fail("timeout")
    return left


def guarded_get(url, cfg, deadline, max_bytes, accept):
    """One GET without following redirects, to a vetted address. Returns
    (status, headers, body bytes, truncated). Raises Fail."""
    parts, host, port = check_url(url, cfg)
    addrs = resolve(host, port, cfg)
    path = urllib.parse.urlunsplit(("", "", parts.path or "/", parts.query, "")) or "/"
    last = "unreachable"
    for ip in addrs:
        timeout = min(_remaining(deadline), cfg.fetch_timeout)
        if parts.scheme == "https":
            conn = PinnedHTTPSConnection(host, port, ip, timeout, cfg.ssl_context)
        else:
            conn = PinnedHTTPConnection(host, port, ip, timeout)
        try:
            try:
                conn.connect()
            except socket.timeout:
                last = "timeout"
                continue
            except ssl.SSLError:
                last = "unreachable"
                continue
            except OSError:
                last = "unreachable"
                continue
            conn.putrequest("GET", path, skip_accept_encoding=True)
            for k, v in (("User-Agent", USER_AGENT), ("Accept", accept),
                         ("Accept-Encoding", "gzip, identity"),
                         ("Accept-Language", "tr,en;q=0.7")):
                conn.putheader(k, v)
            conn.endheaders()
            resp = conn.getresponse()
            body, truncated = read_capped(resp, conn.sock, deadline, max_bytes)
            return resp.status, resp.headers, body, truncated
        except socket.timeout:
            raise Fail("timeout") from None
        except (OSError, http.client.HTTPException):
            raise Fail("unreachable") from None
        finally:
            conn.close()
    raise Fail(last)


def read_capped(resp, sock, deadline, max_bytes):
    """Reads at most max_bytes of the (decoded) body within the deadline; returns
    (bytes, truncated)."""
    encoding = (resp.getheader("Content-Encoding") or "identity").strip().lower()
    if encoding in ("gzip", "x-gzip"):
        decomp = zlib.decompressobj(16 + zlib.MAX_WBITS)
    elif encoding == "deflate":
        decomp = zlib.decompressobj()
    elif encoding in ("identity", ""):
        decomp = None
    else:
        raise Fail("unsupported_type")
    out = bytearray()
    raw_limit = max_bytes * 4 if decomp else max_bytes  # compressed bytes read at most
    raw, eof = 0, False
    while len(out) <= max_bytes and raw <= raw_limit:
        sock.settimeout(min(_remaining(deadline), 10.0))
        chunk = resp.read(65536)
        if not chunk:
            eof = True
            if decomp:
                out += decomp.flush()
            break
        raw += len(chunk)
        if decomp:
            try:
                out += decomp.decompress(chunk, max_bytes + 1 - len(out))
            except zlib.error:
                raise Fail("failed") from None
        else:
            out += chunk
    truncated = len(out) > max_bytes or not eof
    return bytes(out[:max_bytes]), truncated


class RobotsCache:
    def __init__(self):
        self.lock = threading.Lock()
        self.entries = {}  # origin -> (expires, verdict) ; verdict: RobotFileParser | bool

    def allowed(self, url, cfg, deadline):
        parts = urllib.parse.urlsplit(url)
        origin = f"{parts.scheme}://{parts.netloc.lower()}"
        with self.lock:
            hit = self.entries.get(origin)
        if hit and hit[0] > time.monotonic():
            verdict = hit[1]
        else:
            verdict = self._load(origin, cfg, deadline)
            with self.lock:
                if len(self.entries) >= ROBOTS_CACHE_MAX:
                    self.entries.pop(next(iter(self.entries)))
                self.entries[origin] = (time.monotonic() + ROBOTS_TTL_S, verdict)
        if isinstance(verdict, bool):
            return verdict
        return robots_can_fetch(verdict, url)

    def _load(self, origin, cfg, deadline):
        """RFC 9309: 4xx = no rules (allow); 5xx or unreachable = disallow everything.
        401/403 are treated as disallow (conservative). Up to five redirects are followed,
        each hop through the same guard."""
        url = origin + "/robots.txt"
        for _ in range(MAX_REDIRECTS + 1):
            try:
                status, headers, body, _ = guarded_get(url, cfg, deadline, ROBOTS_MAX_BYTES,
                                                       "text/plain, */*;q=0.5")
            except Fail as err:
                if err.code in ("blocked", "timeout", "unreachable", "invalid"):
                    raise  # the page itself could not be fetched either
                return False
            if status in (301, 302, 303, 307, 308) and headers.get("Location"):
                url = urllib.parse.urljoin(url, headers["Location"])
                continue
            if status == 200:
                parser = urllib.robotparser.RobotFileParser()
                parser.parse(body.decode("utf-8", "replace").splitlines())
                return parser
            if status in (401, 403):
                return False
            if 400 <= status < 500:
                return True
            return False
        return False


def robots_can_fetch(parser, url):
    """RFC 9309 group selection: the group whose user-agent equals our product token
    (case-insensitive), else the '*' group. urllib.robotparser.can_fetch matches substrings,
    so a group for 'Fetch' or 'it' would wrongly apply to us."""
    if parser.disallow_all:
        return False
    if parser.allow_all:
        return True
    parts = urllib.parse.urlsplit(urllib.parse.unquote(url))
    path = urllib.parse.quote(urllib.parse.urlunsplit(("", "", parts.path, parts.query, "")))
    path = path or "/"
    for entry in parser.entries:
        if any(agent.strip().lower() == ROBOTS_AGENT for agent in entry.useragents):
            return entry.allowance(path)
    if parser.default_entry:
        return parser.default_entry.allowance(path)
    return True


def media_type(headers):
    raw = headers.get("Content-Type") or ""
    mtype = raw.split(";", 1)[0].strip().lower()
    m = re.search(r"charset\s*=\s*\"?([A-Za-z0-9._:-]+)", raw, re.I)
    return mtype, (m.group(1) if m else None)


def decode_body(body, charset, mtype):
    if not charset and mtype != "text/plain":
        m = re.search(rb"<meta[^>]+charset\s*=\s*[\"']?([A-Za-z0-9._:-]+)", body[:4096], re.I)
        if m:
            charset = m.group(1).decode("ascii", "replace")
    for enc in (charset, "utf-8"):
        if not enc:
            continue
        try:
            return body.decode(enc, "replace")
        except LookupError:
            continue
    return body.decode("utf-8", "replace")


# ---------------------------------------------------------------------------------------------
# Readable text extraction (standard library heuristic, ADR 017)

SKIP_TAGS = {"script", "style", "noscript", "template", "svg", "math", "iframe", "object",
             "embed", "canvas", "nav", "header", "footer", "aside", "form", "button", "select",
             "textarea", "label", "dialog", "head", "video", "audio", "picture", "map"}
VOID_TAGS = {"area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta",
             "param", "source", "track", "wbr"}
BLOCK_TAGS = {"p", "div", "section", "article", "main", "li", "ul", "ol", "dl", "dt", "dd",
              "h1", "h2", "h3", "h4", "h5", "h6", "blockquote", "pre", "table", "tr", "td",
              "th", "caption", "figcaption", "br", "hr", "address", "details", "summary"}
SKIP_ROLES = {"navigation", "banner", "contentinfo", "complementary", "search", "menu",
              "menubar", "dialog", "alert"}
BOILERPLATE = re.compile(
    r"(^|[-_ ])(cookie|cookies|consent|gdpr|banner|share|sharing|social|related|comments?|"
    r"promo|advert|ads|newsletter|subscribe|breadcrumbs?|sidebar|menu|navbar|nav|footer|"
    r"header|masthead|popup|modal|skip-link|sr-only|visually-hidden|infobox|navbox|toc|"
    r"noprint|hatnote|metadata|reflist|references|editsection|sitesub)($|[-_ ])", re.I)


class Extractor(html.parser.HTMLParser):
    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.stack = []  # (tag, skip, main)
        self.blocks = []  # [text parts, link chars, in_main]
        self.cur, self.cur_link, self.cur_main = [], 0, False
        self.title, self.og_title, self.h1 = "", "", ""
        self._in_title = False
        self._in_h1 = False
        self._link_depth = 0

    def _skipping(self):
        return any(s for _, s, _ in self.stack)

    def _in_main(self):
        return any(m for _, _, m in self.stack)

    def _flush(self):
        text = re.sub(r"\s+", " ", "".join(self.cur)).strip()
        if text:
            self.blocks.append((text, self.cur_link, self.cur_main))
        self.cur, self.cur_link, self.cur_main = [], 0, False

    def handle_starttag(self, tag, attrs):
        attrs = {k: (v or "") for k, v in attrs}
        if tag == "meta" and attrs.get("property", "").lower() == "og:title":
            self.og_title = self.og_title or attrs.get("content", "")
        if tag == "title":
            self._in_title = True
        if tag in BLOCK_TAGS:
            self._flush()
        if tag in VOID_TAGS:
            return
        marker = " ".join((attrs.get("class", ""), attrs.get("id", "")))
        skip = (tag in SKIP_TAGS or "hidden" in attrs
                or attrs.get("aria-hidden", "").lower() == "true"
                or attrs.get("role", "").lower() in SKIP_ROLES
                or bool(marker.strip() and tag not in ("body", "html", "main", "article")
                        and BOILERPLATE.search(marker)))
        main = tag in ("article", "main") or attrs.get("role", "").lower() == "main"
        self.stack.append((tag, skip, main))
        if tag == "a":
            self._link_depth += 1
        if tag == "h1" and not self.h1:
            self._in_h1 = True

    def handle_startendtag(self, tag, attrs):
        self.handle_starttag(tag, attrs)
        if tag not in VOID_TAGS:
            self.handle_endtag(tag)

    def handle_endtag(self, tag):
        if tag == "title":
            self._in_title = False
        if tag in BLOCK_TAGS:
            self._flush()
        for i in range(len(self.stack) - 1, -1, -1):
            if self.stack[i][0] == tag:
                for t, _, _ in self.stack[i:]:
                    if t == "a":
                        self._link_depth = max(0, self._link_depth - 1)
                    if t == "h1":
                        self._in_h1 = False
                del self.stack[i:]
                break

    def handle_data(self, data):
        if self._in_title:
            self.title += data
            return
        if self._skipping():
            return
        if self._in_h1:
            self.h1 += data
        self.cur.append(data)
        if self._link_depth:
            self.cur_link += len(data.strip())
        if self._in_main():
            self.cur_main = True

    def result(self):
        self._flush()
        main = [b for b in self.blocks if b[2]]
        blocks = main if sum(len(b[0]) for b in main) >= 200 else self.blocks
        lines, prev = [], None
        for text, link_chars, _ in blocks:
            # Link lists (menus, tag clouds, "related" rails) are mostly anchor text.
            if link_chars > 0.6 * len(text) and len(text) < 300:
                continue
            if text == prev:
                continue
            lines.append(text)
            prev = text
        title = self.og_title or self.title or self.h1
        return clean(title, MAX_TITLE_CHARS), "\n".join(lines)


def extract_readable(markup):
    """(title, text) of an HTML document."""
    parser = Extractor()
    try:
        parser.feed(markup)
        parser.close()
    except (AssertionError, ValueError):  # malformed markup: keep what was parsed
        pass
    return parser.result()


def cut(text, max_chars):
    """Truncates at a line or word boundary near max_chars; returns (text, truncated)."""
    if len(text) <= max_chars:
        return text, False
    head = text[:max_chars]
    for sep in ("\n", " "):
        idx = head.rfind(sep)
        if idx >= max_chars * 0.8:
            return head[:idx].rstrip() + " …", True
    return head.rstrip() + " …", True


def fetch(url, max_chars, cfg, robots):
    """Fetches url through the guard and returns the response dict; raises Fail."""
    deadline = time.monotonic() + cfg.fetch_timeout
    check_url(url, cfg)
    current = url.strip()
    for _ in range(MAX_REDIRECTS + 1):
        if cfg.respect_robots and not robots.allowed(current, cfg, deadline):
            raise Fail("disallowed")
        status, headers, body, truncated = guarded_get(
            current, cfg, deadline, cfg.fetch_max_bytes,
            "text/html, application/xhtml+xml, text/plain;q=0.9")
        if status in (301, 302, 303, 307, 308):
            loc = headers.get("Location")
            if not loc:
                raise Fail("http_error")
            current = urllib.parse.urljoin(current, loc.strip())
            check_url(current, cfg)
            continue
        if status in (404, 410):
            raise Fail("not_found")
        if not 200 <= status < 300:
            raise Fail("http_error")
        mtype, charset = media_type(headers)
        if mtype not in CONTENT_TYPES:
            raise Fail("unsupported_type")
        decoded = decode_body(body, charset, mtype)
        if mtype == "text/plain":
            title = ""
            text = "\n".join(l for l in (re.sub(r"[ \t]+", " ", x).strip()
                                         for x in decoded.splitlines()) if l)
        else:
            title, text = extract_readable(decoded)
        text, cut_short = cut(text, max_chars)
        return {"ok": True, "url": current, "title": title, "text": text,
                "fetched_at": now_iso(), "truncated": truncated or cut_short, "error": None,
                "_bytes": len(body), "_status": status}
    raise Fail("http_error")  # too many redirects


# ---------------------------------------------------------------------------------------------
# Server


def parse_request(raw):
    try:
        req = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        raise Fail("invalid") from None
    if not isinstance(req, dict):
        raise Fail("invalid")
    return req


ALLOWED_KEYS = {"search": {"op", "id", "q", "n", "lang"},
                "fetch": {"op", "id", "url", "max_chars"},
                "health": {"op", "id"}}


def search_response(req_id, ok=False, results=None, backend=None, error=None):
    resp = {"ok": ok, "results": results or [], "backend": backend, "error": error}
    if req_id is not None:
        resp["id"] = req_id
    return resp


def fetch_response(req_id, url=None, error=None):
    resp = {"ok": False, "url": url, "title": "", "text": "", "fetched_at": None,
            "truncated": False, "error": error}
    if req_id is not None:
        resp["id"] = req_id
    return resp


def int_field(req, key, default, lo, hi):
    if key not in req or req[key] is None:
        return default
    val = req[key]
    if isinstance(val, bool) or not isinstance(val, int) or not lo <= val <= hi:
        raise Fail("invalid")
    return val


class Handler(socketserver.StreamRequestHandler):
    def handle(self):
        server = self.server
        self.connection.settimeout(REQUEST_READ_TIMEOUT_S)
        received = time.monotonic()
        try:
            raw = self.rfile.readline(MAX_REQUEST_BYTES + 1)
        except OSError:
            log(action="rejected", reason="read_failed")
            return
        op, req_id = None, None
        try:
            if len(raw) > MAX_REQUEST_BYTES:
                self.drain()
                raise Fail("invalid")
            if not raw.endswith(b"\n"):
                raise Fail("invalid")
            req = parse_request(raw[:-1])
            op = req.get("op")
            if isinstance(req.get("id"), str) and REQUEST_ID.match(req["id"]):
                req_id = req["id"]
            if op not in ALLOWED_KEYS or not set(req) <= ALLOWED_KEYS[op]:
                raise Fail("invalid")
            if "id" in req and req_id is None:
                raise Fail("invalid")
        except Fail as err:
            log(action="request", op=op if op in ALLOWED_KEYS else None, ok=False,
                error=err.code)
            self.reply(fetch_response(req_id, error=err.code) if op == "fetch"
                       else search_response(req_id, error=err.code))
            return
        if op == "health":
            self.reply({**server.health(), **({"id": req_id} if req_id else {})})
            return
        if not server.slots.acquire(blocking=False):
            log(action=op, ok=False, error="busy")
            self.reply(fetch_response(req_id, error="busy") if op == "fetch"
                       else search_response(req_id, error="busy"))
            return
        try:
            if op == "search":
                self.reply(server.do_search(req_id, req, received))
            else:
                self.reply(server.do_fetch(req_id, req, received))
        finally:
            server.slots.release()

    def drain(self):
        """Discards a little of an oversized request so closing does not reset the
        connection before the client reads the error."""
        try:
            self.connection.settimeout(0.2)
            for _ in range(16):
                if not self.connection.recv(65536):
                    break
        except OSError:
            pass

    def reply(self, resp):
        try:
            self.connection.settimeout(REQUEST_READ_TIMEOUT_S)
            self.wfile.write(json.dumps(resp, ensure_ascii=False).encode("utf-8") + b"\n")
            self.wfile.flush()
        except OSError:
            log(action="reply_failed")


class SearchServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True

    def __init__(self, cfg, backends):
        self.cfg = cfg
        self.backends = backends  # ordered: primary first, then the fallbacks
        self.robots = RobotsCache()
        self.slots = threading.BoundedSemaphore(MAX_CONCURRENT)
        prepare_socket_path(cfg.socket)
        old_umask = os.umask(0o177)
        try:
            super().__init__(cfg.socket, Handler)
        finally:
            os.umask(old_umask)
        os.chmod(cfg.socket, 0o600)

    def health(self):
        primary = self.backends[0]
        ok, err = primary.health()
        names = [b.name for b in self.backends]
        if not ok:
            for fb in self.backends[1:]:
                if fb.health()[0]:
                    ok, err = True, f"primary_{err}"
                    break
        return {"ok": ok, "backend": primary.name, "backends": names, "error": err}

    def do_search(self, req_id, req, received):
        try:
            q = req.get("q")
            if not isinstance(q, str) or not q.strip() or len(q) > MAX_QUERY_CHARS:
                raise Fail("invalid")
            n = int_field(req, "n", DEFAULT_N, 1, MAX_N)
            lang = req.get("lang", self.cfg.language)
            if lang is None:
                lang = "auto"
            if not isinstance(lang, str) or not LANG.match(lang):
                raise Fail("invalid")
        except Fail as err:
            log(action="search", ok=False, error=err.code)
            return search_response(req_id, error=err.code)
        deadline = received + self.cfg.search_timeout
        error, backend = "backend_unavailable", self.backends[0]
        for backend in self.backends:
            if time.monotonic() >= deadline:
                error = "timeout"
                break
            started = time.monotonic()
            try:
                results = backend.search(q.strip(), n, lang, deadline)
            except Fail as err:
                error = err.code
                log(action="backend_attempt", op="search", backend=backend.name, error=error,
                    ms=int((time.monotonic() - started) * 1000))
                continue
            log(action="search", ok=True, backend=backend.name, n=n, lang=lang,
                q_chars=len(q), results=len(results),
                duration_ms=int((time.monotonic() - received) * 1000))
            return search_response(req_id, ok=True, results=results, backend=backend.name)
        log(action="search", ok=False, backend=backend.name, error=error,
            duration_ms=int((time.monotonic() - received) * 1000))
        return search_response(req_id, backend=backend.name, error=error)

    def do_fetch(self, req_id, req, received):
        url = req.get("url")
        try:
            max_chars = int_field(req, "max_chars", DEFAULT_MAX_CHARS, MIN_MAX_CHARS,
                                  MAX_MAX_CHARS)
            resp = fetch(url, max_chars, self.cfg, self.robots)
        except Fail as err:
            log(action="fetch", ok=False, error=err.code,
                duration_ms=int((time.monotonic() - received) * 1000))
            return fetch_response(req_id, url=url if isinstance(url, str) else None,
                                  error=err.code)
        except Exception as err:  # noqa: never crash the handler; report as failed
            log(action="fetch", ok=False, error="failed", exc=type(err).__name__)
            return fetch_response(req_id, url=url, error="failed")
        log(action="fetch", ok=True, status=resp.pop("_status"), bytes=resp.pop("_bytes"),
            chars=len(resp["text"]), truncated=resp["truncated"],
            duration_ms=int((time.monotonic() - received) * 1000))
        if req_id is not None:
            resp["id"] = req_id
        return resp

    def server_close(self):
        super().server_close()
        try:
            if stat.S_ISSOCK(os.lstat(self.cfg.socket).st_mode):
                os.unlink(self.cfg.socket)
        except OSError:
            pass


def prepare_socket_path(path):
    parent = os.path.dirname(os.path.abspath(path))
    os.makedirs(parent, mode=0o700, exist_ok=True)
    try:
        mode = os.lstat(path).st_mode
    except FileNotFoundError:
        return
    if not stat.S_ISSOCK(mode):
        raise SystemExit(f"refusing to replace non-socket file at {path}")
    os.unlink(path)


# ---------------------------------------------------------------------------------------------
# Configuration (environment)


def env(name, default=""):
    return os.environ.get(name, default).strip()


def json_env(name):
    raw = env(name)
    if not raw:
        return None
    try:
        val = json.loads(raw)
    except ValueError:
        raise SystemExit(f"{name} must be a JSON object") from None
    if not isinstance(val, dict):
        raise SystemExit(f"{name} must be a JSON object")
    return val


def config_from_env(socket_path=None):
    def num(name, default, kind=int):
        raw = env(name)
        return kind(raw) if raw else default

    backend = env("NEITH_SEARCH_BACKEND", "searxng") or "searxng"
    fallback = [b for b in env("NEITH_SEARCH_FALLBACK").replace(" ", "").split(",") if b]
    ports = env("NEITH_SEARCH_FETCH_PORTS", "80,443")
    deny = [d for d in env("NEITH_SEARCH_FETCH_DENY").replace(" ", "").split(",") if d]
    cfg = argparse.Namespace(
        socket=os.path.abspath(socket_path or env("NEITH_SEARCH_SOCKET",
                                                  "/run/neith/search.sock")),
        backends=[backend] + [b for b in fallback if b != backend],
        language=env("NEITH_SEARCH_LANGUAGE", "tr") or "tr",
        search_timeout=num("NEITH_SEARCH_TIMEOUT_S", 12.0, float),
        searxng_url=env("NEITH_SEARCH_SEARXNG_URL", "http://searxng:8080"),
        http_url=env("NEITH_SEARCH_HTTP_URL") or None,
        http_body=env("NEITH_SEARCH_HTTP_BODY") or None,
        http_headers=json_env("NEITH_SEARCH_HTTP_HEADERS"),
        http_results=env("NEITH_SEARCH_HTTP_RESULTS"),
        http_fields=json_env("NEITH_SEARCH_HTTP_FIELDS"),
        http_name=env("NEITH_SEARCH_HTTP_NAME") or None,
        http_api_key_env=env("NEITH_SEARCH_API_KEY_ENV", "NEITH_SEARCH_API_KEY"),
        fetch_timeout=num("NEITH_SEARCH_FETCH_TIMEOUT_S", 15.0, float),
        fetch_max_bytes=num("NEITH_SEARCH_FETCH_MAX_BYTES", 2 * 1024 * 1024),
        fetch_ports=None if ports == "*" else {int(p) for p in ports.split(",") if p},
        fetch_deny=[ipaddress.ip_network(d, strict=False) for d in (*DEFAULT_DENY, *deny)],
        fetch_allow=[],  # tests only; deliberately not configurable from the environment
        respect_robots=env("NEITH_SEARCH_ROBOTS", "1") != "0",
        resolver=socket.getaddrinfo,
        ssl_context=ssl.create_default_context(),
    )
    for name in cfg.backends:
        if name not in BACKEND_NAMES:
            raise SystemExit(f"unknown search backend {name!r} "
                             f"(known: {', '.join(BACKEND_NAMES)})")
    return cfg


def serve(args):
    cfg = config_from_env(args.socket)
    backends = [make_backend(name, cfg) for name in cfg.backends]
    server = SearchServer(cfg, backends)

    def stop(_signum, _frame):
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    log(action="start", socket=cfg.socket, backends=cfg.backends, language=cfg.language,
        robots=cfg.respect_robots, fetch_max_bytes=cfg.fetch_max_bytes)
    try:
        server.serve_forever()
    finally:
        server.server_close()
        log(action="stop")
    return 0


def client(path, req, timeout):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(timeout)
        sock.connect(path)
        sock.sendall(json.dumps(req, ensure_ascii=False).encode("utf-8") + b"\n")
        buf = b""
        while not buf.endswith(b"\n"):
            chunk = sock.recv(65536)
            if not chunk:
                break
            buf += chunk
    return json.loads(buf.decode("utf-8"))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)
    s = sub.add_parser("serve", help="run the daemon (settings from NEITH_SEARCH_* env)")
    s.add_argument("--socket", default=None)
    q = sub.add_parser("search", help="one search (smoke test; prints counts unless --show)")
    q.add_argument("--socket", required=True)
    q.add_argument("--q", required=True)
    q.add_argument("--n", type=int, default=DEFAULT_N)
    q.add_argument("--lang", default=None)
    q.add_argument("--show", action="store_true")
    f = sub.add_parser("fetch", help="one fetch (smoke test; prints sizes unless --show)")
    f.add_argument("--socket", required=True)
    f.add_argument("--url", required=True)
    f.add_argument("--max-chars", type=int, default=DEFAULT_MAX_CHARS)
    f.add_argument("--show", action="store_true")
    h = sub.add_parser("health", help="backend health")
    h.add_argument("--socket", required=True)
    args = parser.parse_args(argv)
    if args.command == "serve":
        return serve(args)
    if args.command == "search":
        req = {"op": "search", "q": args.q, "n": args.n}
        if args.lang:
            req["lang"] = args.lang
        resp = client(args.socket, req, 30)
        if not args.show:
            resp = {"ok": resp.get("ok"), "backend": resp.get("backend"),
                    "error": resp.get("error"), "results": len(resp.get("results") or [])}
    elif args.command == "fetch":
        resp = client(args.socket, {"op": "fetch", "url": args.url,
                                    "max_chars": args.max_chars}, 30)
        if not args.show:
            resp = {"ok": resp.get("ok"), "error": resp.get("error"),
                    "title_chars": len(resp.get("title") or ""),
                    "text_chars": len(resp.get("text") or ""),
                    "truncated": resp.get("truncated")}
    else:
        resp = client(args.socket, {"op": "health"}, 10)
    print(json.dumps(resp, ensure_ascii=False))
    return 0 if resp.get("ok") else 1


if __name__ == "__main__":
    sys.exit(main())
