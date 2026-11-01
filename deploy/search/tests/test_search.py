"""Tests for neith-search.py with fake HTTP servers (a fake SearXNG, a fake search API and fake
web sites) and a fake resolver. Standard library only; no network, no credentials.

Run: python3 -m unittest discover -s deploy/search/tests -v
"""

import contextlib
import gzip
import http.server
import importlib.util
import io
import ipaddress
import json
import os
import socket
import ssl
import stat
import tempfile
import threading
import time
import unittest
import urllib.parse
from types import SimpleNamespace

HERE = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location("search",
                                               os.path.join(HERE, "..", "neith-search.py"))
search = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(search)

SECRET_Q = "GIZLI-SORGU-4411 beşiktaş"
SECRET_TEXT = "GIZLI-METIN-9902"
SECRET_PATH = "/gizli-yol-5521"
API_KEY = "sk-test-SECRET-KEY-0042"


class FakeWeb:
    """A tiny HTTP server; routes map a path to (status, headers, body) or a callable."""

    def __init__(self):
        self.routes = {}
        self.requests = []
        web = self

        class H(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *a):
                pass

            def _serve(self):
                length = int(self.headers.get("Content-Length") or 0)
                body = self.rfile.read(length) if length else b""
                parts = urllib.parse.urlsplit(self.path)
                web.requests.append(SimpleNamespace(method=self.command, path=parts.path,
                                                    query=urllib.parse.parse_qs(parts.query),
                                                    headers=dict(self.headers), body=body))
                route = web.routes.get(parts.path)
                if callable(route):
                    route = route(self)
                    if route is None:
                        return
                status, headers, payload = route or (404, {"Content-Type": "text/plain"},
                                                     b"nope")
                if isinstance(payload, str):
                    payload = payload.encode("utf-8")
                self.send_response(status)
                for k, v in headers.items():
                    self.send_header(k, v)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            do_GET = _serve
            do_POST = _serve

        class Quiet(http.server.ThreadingHTTPServer):
            def handle_error(self, request, client_address):
                pass  # clients that gave up (timeout tests) are expected

        self.httpd = Quiet(("127.0.0.1", 0), H)
        self.httpd.daemon_threads = True
        self.port = self.httpd.server_address[1]
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def url(self, path="/"):
        return f"http://127.0.0.1:{self.port}{path}"

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()


def html_page(title, body):
    return (200, {"Content-Type": "text/html; charset=utf-8"},
            f"<!doctype html><html><head><title>{title}</title>"
            f"<script>var x = '{SECRET_TEXT}-script';</script></head><body>{body}</body></html>")


def make_cfg(tmp, **over):
    hosts = {}

    def resolver(host, port, type=0):  # noqa: A002 - mirrors socket.getaddrinfo
        if host not in hosts:
            raise socket.gaierror("unknown host")
        out = []
        for addr in hosts[host]:
            fam = socket.AF_INET6 if ":" in addr else socket.AF_INET
            out.append((fam, socket.SOCK_STREAM, 6, "", (addr, port)))
        return out

    cfg = SimpleNamespace(
        socket=os.path.join(tmp, "run", "search.sock"),
        backends=["searxng"], language="tr", search_timeout=5.0,
        searxng_url=None, http_url=None, http_body=None, http_headers=None, http_results="",
        http_fields=None, http_name=None, http_api_key_env="NEITH_TEST_SEARCH_KEY",
        fetch_timeout=3.0, fetch_max_bytes=256 * 1024, fetch_ports=None,
        fetch_deny=[ipaddress.ip_network(d) for d in search.DEFAULT_DENY],
        fetch_allow=[ipaddress.ip_network("127.0.0.1/32")],
        respect_robots=True, resolver=resolver, ssl_context=ssl.create_default_context(),
        hosts=hosts)
    for k, v in over.items():
        setattr(cfg, k, v)
    return cfg


class ServerCase(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.web = FakeWeb()
        self.cfg = make_cfg(self.tmp)
        self.cfg.hosts.update({"site.test": ["127.0.0.1"]})
        self.server = None
        self.log = io.StringIO()
        self._redirect = contextlib.redirect_stderr(self.log)
        self._redirect.__enter__()

    def tearDown(self):
        self._redirect.__exit__(None, None, None)
        if self.server:
            self.server.shutdown()
            self.server.server_close()
        self.web.close()

    def start(self):
        backends = [search.make_backend(n, self.cfg) for n in self.cfg.backends]
        self.server = search.SearchServer(self.cfg, backends)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def ask(self, req, raw=None):
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(15)
            s.connect(self.cfg.socket)
            s.sendall(raw if raw is not None else
                      json.dumps(req, ensure_ascii=False).encode() + b"\n")
            if raw is not None:
                s.shutdown(socket.SHUT_WR)
            buf = b""
            while not buf.endswith(b"\n"):
                chunk = s.recv(65536)
                if not chunk:
                    break
                buf += chunk
        return json.loads(buf)

    def site(self, path):
        return f"http://site.test:{self.web.port}{path}"


SEARXNG_JSON = {
    "query": "x", "number_of_results": 3,
    "results": [
        {"title": "Fikstür <b>2026</b>", "url": "https://example.com/a",
         "content": "Maç   programı\n burada", "engine": "brave"},
        {"title": "Dup", "url": "https://example.com/a", "content": "dup", "engine": "bing"},
        {"title": "Bad scheme", "url": "javascript:alert(1)", "content": "", "engine": "x"},
        {"title": "B", "url": "https://example.org/b", "content": "ikinci", "engine": "ddg"},
        {"title": "C", "url": "http://example.net/c", "content": "üçüncü"},
    ],
    "unresponsive_engines": [],
}


class SearchTests(ServerCase):
    def test_searxng_maps_and_limits_results(self):
        self.web.routes["/search"] = (200, {"Content-Type": "application/json"},
                                      json.dumps(SEARXNG_JSON))
        self.cfg.searxng_url = self.web.url()
        self.start()
        resp = self.ask({"op": "search", "q": SECRET_Q, "n": 2, "id": "r1"})
        self.assertTrue(resp["ok"], resp)
        self.assertEqual(resp["backend"], "searxng")
        self.assertEqual(resp["id"], "r1")
        self.assertIsNone(resp["error"])
        self.assertEqual(resp["results"], [
            {"title": "Fikstür 2026", "url": "https://example.com/a",
             "snippet": "Maç programı burada", "engine": "brave"},
            {"title": "B", "url": "https://example.org/b", "snippet": "ikinci",
             "engine": "ddg"}])
        req = self.web.requests[-1]
        self.assertEqual(req.query["q"], [SECRET_Q])
        self.assertEqual(req.query["format"], ["json"])
        self.assertEqual(req.query["language"], ["tr"])
        self.assertNotIn(SECRET_Q.split()[0], self.log.getvalue())

    def test_default_engine_name_and_lang_auto(self):
        self.web.routes["/search"] = (200, {"Content-Type": "application/json"},
                                      json.dumps(SEARXNG_JSON))
        self.cfg.searxng_url = self.web.url()
        self.start()
        resp = self.ask({"op": "search", "q": "x", "lang": "auto"})
        self.assertEqual(len(resp["results"]), 3)
        self.assertEqual(resp["results"][2]["engine"], "searxng")
        self.assertNotIn("language", self.web.requests[-1].query)

    def test_fallback_to_http_api_get_with_key_header(self):
        self.web.routes["/search"] = (503, {}, b"down")
        api = {"data": {"items": [{"name": "API sonucu", "link": "https://api.example/r",
                                   "desc": {"text": "özet"}}]}}
        self.web.routes["/api"] = (200, {"Content-Type": "application/json"}, json.dumps(api))
        self.cfg.searxng_url = self.web.url()
        self.cfg.backends = ["searxng", "http-api"]
        self.cfg.http_url = self.web.url("/api?query={q}&count={n}&hl={lang}")
        self.cfg.http_headers = {"X-Api-Key": "{key}"}
        self.cfg.http_results = "data.items"
        self.cfg.http_fields = {"title": "name", "url": "link", "snippet": "desc.text"}
        self.cfg.http_name = "example-api"
        os.environ["NEITH_TEST_SEARCH_KEY"] = API_KEY
        self.addCleanup(os.environ.pop, "NEITH_TEST_SEARCH_KEY", None)
        self.start()
        resp = self.ask({"op": "search", "q": "a&b c", "n": 3})
        self.assertTrue(resp["ok"], resp)
        self.assertEqual(resp["backend"], "http-api")
        self.assertEqual(resp["results"], [{"title": "API sonucu",
                                            "url": "https://api.example/r",
                                            "snippet": "özet", "engine": "example-api"}])
        req = self.web.requests[-1]
        self.assertEqual(req.query, {"query": ["a&b c"], "count": ["3"], "hl": ["tr"]})
        self.assertEqual(req.headers.get("X-Api-Key"), API_KEY)
        self.assertNotIn(API_KEY, self.log.getvalue())
        self.assertIn('"backend_attempt"', self.log.getvalue())

    def test_http_api_post_body_template(self):
        self.web.routes["/post"] = (200, {"Content-Type": "application/json"},
                                    json.dumps([{"title": "T", "url": "https://x.example/",
                                                 "snippet": "s"}]))
        self.cfg.backends = ["http-api"]
        self.cfg.http_url = self.web.url("/post")
        self.cfg.http_body = '{"query": "{q}", "max_results": {n}, "api_key": "{key}"}'
        self.start()
        resp = self.ask({"op": "search", "q": 'tırnak " ve \\ ters', "n": 4})
        self.assertTrue(resp["ok"], resp)
        req = self.web.requests[-1]
        self.assertEqual(req.method, "POST")
        self.assertEqual(json.loads(req.body),
                         {"query": 'tırnak " ve \\ ters', "max_results": 4, "api_key": ""})

    def test_all_engines_unresponsive_counts_as_unavailable(self):
        self.web.routes["/search"] = (200, {"Content-Type": "application/json"},
                                      json.dumps({"results": [],
                                                  "unresponsive_engines": [["brave", "x"]]}))
        self.cfg.searxng_url = self.web.url()
        self.start()
        resp = self.ask({"op": "search", "q": "x"})
        self.assertEqual((resp["ok"], resp["error"]), (False, "backend_unavailable"))

    def test_empty_results_are_ok(self):
        self.web.routes["/search"] = (200, {"Content-Type": "application/json"},
                                      json.dumps({"results": [], "unresponsive_engines": []}))
        self.cfg.searxng_url = self.web.url()
        self.start()
        resp = self.ask({"op": "search", "q": "x"})
        self.assertEqual((resp["ok"], resp["results"]), (True, []))

    def test_backend_down_and_garbage(self):
        self.cfg.searxng_url = "http://127.0.0.1:1"
        self.start()
        self.assertEqual(self.ask({"op": "search", "q": "x"})["error"], "backend_unavailable")
        self.server.backends[0].base = self.web.url()
        self.web.routes["/search"] = (200, {"Content-Type": "application/json"}, b"not json")
        self.assertEqual(self.ask({"op": "search", "q": "x"})["error"], "failed")
        self.web.routes["/search"] = (400, {}, b"bad")
        self.assertEqual(self.ask({"op": "search", "q": "x"})["error"], "failed")

    def test_backend_timeout(self):
        def slow(_h):
            time.sleep(2.0)
            return (200, {"Content-Type": "application/json"}, b"{}")
        self.web.routes["/search"] = slow
        self.cfg.searxng_url = self.web.url()
        self.cfg.search_timeout = 0.8
        self.start()
        t = time.monotonic()
        resp = self.ask({"op": "search", "q": "x"})
        self.assertEqual(resp["error"], "timeout")
        self.assertLess(time.monotonic() - t, 1.8)

    def test_invalid_requests(self):
        self.cfg.searxng_url = self.web.url()
        self.start()
        cases = [{"op": "search"}, {"op": "search", "q": "  "},
                 {"op": "search", "q": "x" * 401}, {"op": "search", "q": "x", "n": 0},
                 {"op": "search", "q": "x", "n": 11}, {"op": "search", "q": "x", "n": True},
                 {"op": "search", "q": "x", "lang": "türkçe"},
                 {"op": "search", "q": "x", "extra": 1}, {"op": "nope"}, ["op"],
                 {"op": "search", "q": "x", "id": "bad id!"}]
        for req in cases:
            resp = self.ask(req)
            self.assertEqual((resp["ok"], resp["error"]), (False, "invalid"), req)
            self.assertEqual(set(resp) - {"id"}, {"ok", "results", "backend", "error"})
        for raw in (b"not json\n", b'{"op":"search","q":"x"}', b"x" * 9000 + b"\n"):
            self.assertEqual(self.ask(None, raw=raw)["error"], "invalid")
        self.assertEqual(self.web.requests, [])

    def test_health(self):
        self.web.routes["/healthz"] = (200, {}, b"OK")
        self.cfg.searxng_url = self.web.url()
        self.cfg.backends = ["searxng", "http-api"]
        self.start()
        self.assertEqual(self.ask({"op": "health", "id": "h"}),
                         {"ok": True, "backend": "searxng", "backends": ["searxng", "http-api"],
                          "error": None, "id": "h"})
        self.web.routes["/healthz"] = (503, {}, b"no")
        self.assertEqual(self.ask({"op": "health"})["error"], "backend_unavailable")
        self.server.backends[1].cfg.http_url = "https://api.example/q={q}"
        resp = self.ask({"op": "health"})
        self.assertEqual((resp["ok"], resp["error"]), (True, "primary_backend_unavailable"))
        self.assertEqual([r.path for r in self.web.requests], ["/healthz"] * 3)

    def test_socket_mode(self):
        self.start()
        st = os.stat(self.cfg.socket)
        self.assertTrue(stat.S_ISSOCK(st.st_mode))
        self.assertEqual(stat.S_IMODE(st.st_mode), 0o600)


ARTICLE = f"""
<header class="site-header"><a href="/">Ana sayfa</a> <a href="/x">Spor</a></header>
<nav><ul><li><a href="/1">Menü bir</a></li><li><a href="/2">Menü iki</a></li></ul></nav>
<div class="cookie-consent">Çerezleri kabul ediyor musunuz?</div>
<main>
 <article>
  <h1>Beşiktaş&#39;ın maç programı</h1>
  <p>Beşiktaş bu hafta sonu deplasmanda oynayacak. Maç saat 20.00&#39;de başlayacak ve
     canlı yayınlanacak. {SECRET_TEXT}</p>
  <p>Teknik direktör kadroda iki değişiklik yapmayı planlıyor; sakat oyuncuların durumu
     cuma günkü antrenmanda netleşecek.</p>
  <ul class="tags"><li><a href="/t1">etiket</a></li></ul>
  <div class="share-buttons"><a href="#">Paylaş</a></div>
 </article>
 <aside>Reklam alanı</aside>
</main>
<footer>© 2026 Örnek</footer>
"""


class FetchTests(ServerCase):
    def setUp(self):
        super().setUp()
        self.web.routes["/robots.txt"] = (200, {"Content-Type": "text/plain"},
                                          "User-agent: *\nDisallow: /private\n")
        self.start()

    def fetch(self, url, **kw):
        return self.ask({"op": "fetch", "url": url, **kw})

    def test_readable_article(self):
        self.web.routes[SECRET_PATH] = html_page("Maç programı | Örnek", ARTICLE)
        resp = self.fetch(self.site(SECRET_PATH))
        self.assertTrue(resp["ok"], resp)
        self.assertEqual(resp["title"], "Maç programı | Örnek")
        self.assertEqual(resp["url"], self.site(SECRET_PATH))
        text = resp["text"]
        self.assertTrue(text.startswith("Beşiktaş'ın maç programı\nBeşiktaş bu hafta sonu"),
                        text)
        self.assertIn("cuma günkü antrenmanda netleşecek.", text)
        for junk in ("Ana sayfa", "Menü", "Çerez", "Reklam", "©", "etiket", "Paylaş",
                     "script"):
            self.assertNotIn(junk, text)
        self.assertFalse(resp["truncated"])
        self.assertRegex(resp["fetched_at"], r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\+00:00$")
        logs = self.log.getvalue()
        for secret in (SECRET_TEXT, SECRET_PATH, "site.test", "Maç"):
            self.assertNotIn(secret, logs)
        self.assertIn('"action": "fetch"', logs)
        ua = [r.headers.get("User-Agent") for r in self.web.requests]
        self.assertTrue(all(u and u.startswith("Neith/") for u in ua))

    def test_page_without_main_uses_body_and_og_title(self):
        body = ("<div class='menu'><a href='/'>x</a></div>"
                "<div><p>Birinci paragraf metni.</p><p>İkinci paragraf.</p></div>")
        status, headers, page = html_page("Eski başlık", body)
        page = page.replace("<head>", "<head><meta property='og:title' content='OG Başlık'>")
        self.web.routes["/plain-layout"] = (status, headers, page)
        resp = self.fetch(self.site("/plain-layout"))
        self.assertEqual(resp["title"], "OG Başlık")
        self.assertEqual(resp["text"], "Birinci paragraf metni.\nİkinci paragraf.")

    def test_max_chars_truncates_at_word_boundary(self):
        words = " ".join(f"kelime{i}" for i in range(400))
        self.web.routes["/long"] = html_page("Uzun", f"<p>{words}</p>")
        resp = self.fetch(self.site("/long"), max_chars=300)
        self.assertTrue(resp["truncated"])
        self.assertLessEqual(len(resp["text"]), 302)
        self.assertTrue(resp["text"].endswith(" …"))
        self.assertRegex(resp["text"][:-2], r"kelime\d+$")

    def test_size_cap_marks_truncated(self):
        self.cfg.fetch_max_bytes = 4096
        self.web.routes["/big"] = html_page("Büyük", "<p>" + "a " * 20000 + "</p>")
        resp = self.fetch(self.site("/big"))
        self.assertTrue(resp["ok"])
        self.assertTrue(resp["truncated"])

    def test_plain_text_gzip_and_legacy_charset(self):
        raw = "Merhaba dünya\n\n  şğıİ   satır  \n".encode("cp1254")
        self.web.routes["/t.txt"] = (200, {"Content-Type": "text/plain; charset=windows-1254",
                                           "Content-Encoding": "gzip"}, gzip.compress(raw))
        resp = self.fetch(self.site("/t.txt"))
        self.assertTrue(resp["ok"], resp)
        self.assertEqual(resp["text"], "Merhaba dünya\nşğıİ satır")
        self.assertEqual(resp["title"], "")

    def test_meta_charset(self):
        page = ("<html><head><meta charset='iso-8859-9'><title>Başlık</title></head>"
                "<body><p>Çalışma günü</p></body></html>").encode("iso-8859-9")
        self.web.routes["/m"] = (200, {"Content-Type": "text/html"}, page)
        resp = self.fetch(self.site("/m"))
        self.assertEqual((resp["title"], resp["text"]), ("Başlık", "Çalışma günü"))

    def test_unsupported_type_and_status_codes(self):
        self.web.routes["/img"] = (200, {"Content-Type": "image/png"}, b"\x89PNG")
        self.web.routes["/err"] = (500, {"Content-Type": "text/html"}, b"boom")
        self.web.routes["/gone"] = (410, {"Content-Type": "text/html"}, b"gone")
        self.assertEqual(self.fetch(self.site("/img"))["error"], "unsupported_type")
        self.assertEqual(self.fetch(self.site("/err"))["error"], "http_error")
        self.assertEqual(self.fetch(self.site("/gone"))["error"], "not_found")
        self.assertEqual(self.fetch(self.site("/missing"))["error"], "not_found")
        resp = self.fetch(self.site("/img"))
        self.assertEqual(set(resp), {"ok", "url", "title", "text", "fetched_at", "truncated",
                                     "error"})

    def test_robots_disallow(self):
        self.web.routes["/private/x"] = html_page("Gizli", "<p>gizli</p>")
        resp = self.fetch(self.site("/private/x"))
        self.assertEqual((resp["ok"], resp["error"]), (False, "disallowed"))
        self.assertNotIn("/private/x", [r.path for r in self.web.requests])

    def test_robots_cached_and_5xx_disallows(self):
        self.web.routes["/a"] = html_page("A", "<p>a</p>")
        self.fetch(self.site("/a"))
        self.fetch(self.site("/a"))
        self.assertEqual([r.path for r in self.web.requests].count("/robots.txt"), 1)
        self.cfg.hosts["other.test"] = ["127.0.0.1"]
        self.web.routes["/robots.txt"] = (503, {}, b"")
        resp = self.fetch(f"http://other.test:{self.web.port}/a")
        self.assertEqual(resp["error"], "disallowed")

    def test_robots_group_matching_is_exact(self):
        self.web.routes["/robots.txt"] = (
            200, {"Content-Type": "text/plain"},
            "User-agent: Fetch\nDisallow: /\n\nUser-agent: it\nDisallow: /\n\n"
            "User-agent: *\nDisallow: /w/\n")
        self.web.routes["/wiki/Be%C5%9Fikta%C5%9F"] = html_page("Vikipedi", "<p>kulüp</p>")
        self.assertEqual(self.fetch(self.site("/wiki/Be%C5%9Fikta%C5%9F"))["text"], "kulüp")
        self.assertEqual(self.fetch(self.site("/w/index.php"))["error"], "disallowed")
        self.server.robots.entries.clear()
        self.web.routes["/robots.txt"] = (200, {"Content-Type": "text/plain"},
                                          "User-agent: NEITH\nDisallow: /wiki/\n\n"
                                          "User-agent: *\nDisallow:\n")
        self.assertEqual(self.fetch(self.site("/wiki/x"))["error"], "disallowed")

    def test_robots_404_allows(self):
        self.web.routes.pop("/robots.txt")
        self.web.routes["/a"] = html_page("A", "<p>serbest</p>")
        self.assertEqual(self.fetch(self.site("/a"))["text"], "serbest")

    def test_redirects_followed_and_rechecked(self):
        self.web.routes["/r1"] = (302, {"Location": "/r2"}, b"")
        self.web.routes["/r2"] = html_page("Son", "<p>vardık</p>")
        resp = self.fetch(self.site("/r1"))
        self.assertEqual((resp["ok"], resp["url"], resp["text"]),
                         (True, self.site("/r2"), "vardık"))
        self.cfg.hosts["lan.test"] = ["10.10.10.20"]
        self.web.routes["/evil"] = (301, {"Location": "http://lan.test/admin"}, b"")
        self.assertEqual(self.fetch(self.site("/evil"))["error"], "blocked")
        self.web.routes["/evil2"] = (301, {"Location": "file:///etc/passwd"}, b"")
        self.assertEqual(self.fetch(self.site("/evil2"))["error"], "invalid")
        self.web.routes["/loop"] = (302, {"Location": "/loop"}, b"")
        self.assertEqual(self.fetch(self.site("/loop"))["error"], "http_error")

    def test_ssrf_guard(self):
        self.cfg.fetch_allow = []  # loopback no longer allowed
        hosts = {"loop.test": ["127.0.0.1"], "lan.test": ["10.10.10.5"],
                 "rfc1918.test": ["192.168.1.1"], "meta.test": ["169.254.169.254"],
                 "v6loop.test": ["::1"], "mapped.test": ["::ffff:10.0.0.1"],
                 "cgnat.test": ["100.64.0.1"], "ula.test": ["fd00::1"],
                 "mixed.test": ["93.184.215.14", "10.0.0.7"], "zero.test": ["0.0.0.0"],
                 "mcast.test": ["224.0.0.1"]}
        self.cfg.hosts.update(hosts)
        for host in [*hosts, "site.test"]:
            resp = self.fetch(f"http://{host}/")
            self.assertEqual((resp["ok"], resp["error"]), (False, "blocked"), host)
        for literal in ("http://127.0.0.1/", "http://[::1]/", "http://10.10.10.1/",
                        "http://169.254.169.254/latest/meta-data/"):
            self.assertEqual(self.fetch(literal)["error"], "blocked", literal)
        self.assertEqual(self.web.requests, [])

    def test_deny_list_beats_global(self):
        self.cfg.fetch_allow = []
        self.cfg.fetch_deny.append(ipaddress.ip_network("93.184.215.0/24"))
        self.cfg.hosts["pub.test"] = ["93.184.215.14"]
        self.assertEqual(self.fetch("http://pub.test/")["error"], "blocked")

    def test_url_validation_and_ports(self):
        for url in ("file:///etc/passwd", "ftp://site.test/", "gopher://x/", "",
                    "http://user:pw@site.test/", "http:///nohost", "http://site.test:99999/",
                    "https://" + "a" * 2100 + ".test/"):
            self.assertEqual(self.fetch(url)["error"], "invalid", url)
        self.assertEqual(self.ask({"op": "fetch"})["error"], "invalid")
        self.assertEqual(self.ask({"op": "fetch", "url": 5})["error"], "invalid")
        for mc in (10, 20001, "4000"):
            self.assertEqual(self.fetch(self.site("/"), max_chars=mc)["error"], "invalid")
        self.cfg.fetch_ports = {80, 443}
        self.assertEqual(self.fetch(self.site("/"))["error"], "blocked")
        self.assertEqual(self.fetch("http://unknown.test/")["error"], "unreachable")

    def test_timeout(self):
        def slow(_h):
            time.sleep(3.0)
            return html_page("Yavaş", "<p>geç</p>")
        self.web.routes["/slow"] = slow
        self.cfg.fetch_timeout = 1.0
        t = time.monotonic()
        self.assertEqual(self.fetch(self.site("/slow"))["error"], "timeout")
        self.assertLess(time.monotonic() - t, 2.5)

    def test_robots_off(self):
        self.cfg.respect_robots = False
        self.web.routes["/private/x"] = html_page("Gizli", "<p>açık</p>")
        self.assertEqual(self.fetch(self.site("/private/x"))["text"], "açık")


class UnitTests(unittest.TestCase):
    def test_json_path(self):
        doc = {"a": {"b": [{"c": 1}, {"c": 2}]}}
        self.assertEqual(search.json_path(doc, "a.b.1.c"), 2)
        self.assertIsNone(search.json_path(doc, "a.x.c"))
        self.assertIs(search.json_path(doc, ""), doc)

    def test_extractor_handles_broken_markup(self):
        title, text = search.extract_readable(
            "<html><body><p>Bir<p>İki <b>kalın<div>Üç</body>")
        self.assertEqual(text, "Bir\nİki kalın\nÜç")

    def test_link_heavy_blocks_dropped(self):
        _, text = search.extract_readable(
            "<div><a href=1>Haberler</a> <a href=2>Spor</a> <a href=3>Ekonomi</a></div>"
            "<p>Gerçek içerik <a href=4>bağlantı</a> ile birlikte uzun bir cümle.</p>")
        self.assertEqual(text, "Gerçek içerik bağlantı ile birlikte uzun bir cümle.")

    def test_config_from_env(self):
        keys = ("NEITH_SEARCH_BACKEND", "NEITH_SEARCH_FALLBACK", "NEITH_SEARCH_FETCH_PORTS",
                "NEITH_SEARCH_FETCH_DENY", "NEITH_SEARCH_HTTP_HEADERS")
        saved = {k: os.environ.pop(k, None) for k in keys}
        try:
            cfg = search.config_from_env("/tmp/x.sock")
            self.assertEqual(cfg.backends, ["searxng"])
            self.assertEqual(cfg.fetch_ports, {80, 443})
            self.assertEqual(cfg.fetch_allow, [])
            self.assertIn(ipaddress.ip_network("10.10.10.0/24"), cfg.fetch_deny)
            os.environ.update({"NEITH_SEARCH_BACKEND": "http-api",
                               "NEITH_SEARCH_FALLBACK": "searxng, http-api",
                               "NEITH_SEARCH_FETCH_PORTS": "*",
                               "NEITH_SEARCH_FETCH_DENY": "203.0.113.0/24",
                               "NEITH_SEARCH_HTTP_HEADERS": '{"Authorization": "Bearer {key}"}'})
            cfg = search.config_from_env("/tmp/x.sock")
            self.assertEqual(cfg.backends, ["http-api", "searxng"])
            self.assertIsNone(cfg.fetch_ports)
            self.assertIn(ipaddress.ip_network("203.0.113.0/24"), cfg.fetch_deny)
            self.assertEqual(cfg.http_headers, {"Authorization": "Bearer {key}"})
            os.environ["NEITH_SEARCH_BACKEND"] = "nope"
            with self.assertRaises(SystemExit):
                search.config_from_env("/tmp/x.sock")
        finally:
            for k, v in saved.items():
                os.environ.pop(k, None)
                if v is not None:
                    os.environ[k] = v


if __name__ == "__main__":
    unittest.main()
