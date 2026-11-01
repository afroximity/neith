# Search and fetch service (capabilities batch 1, ADR 017)

Gives the model's `web_search` and `fetch_page` tools a local, key-free way to look things up. The core sends a query or a URL over a Unix socket; the service answers with result links or the readable text of one page. Search backends are pluggable: a self-hosted SearXNG metasearch container (default, no account, no key) and `http-api`, a generic adapter for any JSON search API described by configuration (cloud or self-hosted).

| Piece | Where |
| --- | --- |
| Compose | `compose.yaml` (project `neith-search`): `searxng` (pinned by digest, no published port) + `search` (the daemon) |
| SearXNG settings | `searxng/settings.yml` (JSON output, Turkish default language, engine list, limiter and public-instance features off) |
| Image | `Dockerfile` (digest-pinned `python:3.12-slim-bookworm`, standard library only, no third-party packages) |
| Daemon | `neith-search.py`: socket server, backends, guarded fetch, text extraction, `search`/`fetch`/`health` CLI |
| Tests | `tests/test_search.py` (fake SearXNG, fake search API, fake web sites, fake resolver; no network) |

## Socket protocol (interface 3)

NDJSON, one request per connection, `var/run/search.sock` (container `/run/neith/search.sock`), mode 0600, owned by `NEITH_UID`. Every request may carry an `id` (`[A-Za-z0-9._:-]{1,128}`), echoed back. Unknown keys are `invalid`.

```json
{"op":"search","q":"beşiktaş maç programı","n":5,"lang":"tr"}
{"ok":true,"results":[{"title":"…","url":"https://…","snippet":"…","engine":"brave"}],"backend":"searxng","error":null}

{"op":"fetch","url":"https://…","max_chars":4000}
{"ok":true,"url":"https://…(after redirects)","title":"…","text":"…","fetched_at":"2026-11-01T13:05:00+00:00","truncated":false,"error":null}

{"op":"health"}
{"ok":true,"backend":"searxng","backends":["searxng"],"error":null}
```

- **search**: `q` 1..400 characters; `n` 1..10 (default 5); `lang` an ISO code (`tr`, `en`, `de-DE`) or `auto`/`null` for no language preference (default `NEITH_SEARCH_LANGUAGE`). Results are http(s) only, de-duplicated by URL, titles ≤ 300 and snippets ≤ 500 characters with markup removed. An empty list is a valid answer. Errors: `invalid`, `timeout`, `backend_unavailable` (unreachable, 401/403/404/408/429/5xx, or every SearXNG engine unresponsive; the next fallback backend is tried), `failed` (other 4xx, unparsable body), `busy` (more than 8 requests in flight).
- **fetch**: `url` http/https, ≤ 2048 characters, no user:password; `max_chars` 200..20000 (default 4000). Errors: `invalid` (scheme, syntax, redirect to a non-http URL), `blocked` (address guard or port), `disallowed` (robots.txt), `unsupported_type`, `not_found` (404/410), `http_error` (other status, too many redirects), `timeout`, `unreachable` (DNS, connect, TLS), `failed`, `busy`. `truncated` is true when the body hit the byte cap or the text was cut at `max_chars` (cut at a line or word boundary, marked with `…`).
- **health**: probes SearXNG's `/healthz`; `http-api` reports `ok` when configured, without a request (no quota spent). `error` is `not_configured`, `backend_unavailable`, `timeout`, or `primary_<reason>` when only a fallback can serve.
- Logs (`docker logs`) are JSON lines: operation, outcome, error code, backend, result count, query length, HTTP status, byte and character counts, durations. Never the query, URL, host, title, page text or API key.

### Fetch safety

- **Address guard.** Every hop (the first request, each redirect, and each robots.txt request) resolves the host and is refused unless *every* address is globally routable: private, loopback, link-local (cloud metadata), CGNAT, unique-local, multicast, reserved and unspecified addresses are blocked, IPv4-mapped IPv6 is unwrapped, and the LAN `10.10.10.0/24` is on an explicit deny list (`NEITH_SEARCH_FETCH_DENY` adds more). The connection is opened to the vetted address (TLS still verifies the host name), so a DNS answer cannot change between check and use. Ports: 80 and 443 by default. The Docker network itself (172.16/12) is private, so neither SearXNG nor other containers can be fetched.
- **robots.txt** (RFC 9309) is checked for every hop, cached per origin for an hour. The group for product token `neith` (exact, case-insensitive) applies, else `*`; 4xx = no rules, 401/403 and 5xx = disallow, unreachable = `unreachable`. `NEITH_SEARCH_ROBOTS=0` turns this off (not recommended).
- **Caps.** 15 s per fetch including redirects and robots, at most 5 redirects, 2 MiB of decoded body (gzip/deflate decompressed with the same cap), content types `text/html`, `application/xhtml+xml`, `text/plain`. Charset from the header, then `<meta charset>`, else UTF-8.
- **Readable text** comes from a standard-library extractor (no third-party parser to pin and audit): scripts, styles, `nav`/`header`/`footer`/`aside`/forms, hidden elements, ARIA navigation/banner/complementary roles and elements whose class or id names boilerplate (cookie, share, menu, sidebar, infobox, toc, …) are dropped; `<article>`/`<main>` is preferred when it holds at least 200 characters; link-dominated short blocks (menus, tag lists) are removed; blocks become lines. The title is `og:title`, else `<title>`, else the first `h1`.

Search backends are configured by the operator and are not guarded (SearXNG lives on the private project network).

## Configuration (`.env`, all optional except the UID/GID)

| Variable | Default | Meaning |
| --- | --- | --- |
| `NEITH_UID`, `NEITH_GID` | required | user the daemon runs as and owner of the socket |
| `NEITH_SEARCH_BACKEND` | `searxng` | primary backend: `searxng` or `http-api` |
| `NEITH_SEARCH_FALLBACK` | empty | comma-separated backends tried after the primary fails |
| `NEITH_SEARCH_LANGUAGE` | `tr` | default search language |
| `NEITH_SEARCH_TIMEOUT_S` | `12` | total time for one search across backends |
| `NEITH_SEARCH_HTTP_URL` | empty | `http-api`: URL template; `{q}`, `{n}`, `{lang}`, `{key}` are URL-encoded |
| `NEITH_SEARCH_HTTP_BODY` | empty | `http-api`: JSON body template (switches to POST); placeholders are JSON-escaped inside strings |
| `NEITH_SEARCH_HTTP_HEADERS` | empty | `http-api`: JSON object of headers; `{key}` in values is the API key |
| `NEITH_SEARCH_HTTP_RESULTS` | empty | `http-api`: dotted path to the result list (`web.results`, `data.0.items`; empty = top level) |
| `NEITH_SEARCH_HTTP_FIELDS` | `{"title":"title","url":"url","snippet":"snippet"}` | `http-api`: dotted paths inside one result |
| `NEITH_SEARCH_HTTP_NAME` | `http-api` | `http-api`: value of `engine` in results |
| `NEITH_SEARCH_API_KEY` | empty | `http-api`: the key (only substituted where `{key}` appears) |
| `NEITH_SEARCH_FETCH_TIMEOUT_S` | `15` | fetch deadline |
| `NEITH_SEARCH_FETCH_MAX_BYTES` | `2097152` | decoded body cap |
| `NEITH_SEARCH_FETCH_PORTS` | `80,443` | allowed ports (`*` = any) |
| `NEITH_SEARCH_FETCH_DENY` | empty | extra CIDRs to refuse (added to `10.10.10.0/24`) |
| `NEITH_SEARCH_ROBOTS` | `1` | `0` ignores robots.txt |

Example `http-api` configuration for a JSON search API with a header key (names are placeholders; check the provider's documentation and terms):

```sh
NEITH_SEARCH_BACKEND=http-api
NEITH_SEARCH_FALLBACK=searxng
NEITH_SEARCH_HTTP_URL=https://<provider>/search?q={q}&count={n}&lang={lang}
NEITH_SEARCH_HTTP_HEADERS={"Accept":"application/json","X-Api-Key":"{key}"}
NEITH_SEARCH_HTTP_RESULTS=web.results
NEITH_SEARCH_HTTP_FIELDS={"title":"title","url":"url","snippet":"description"}
NEITH_SEARCH_HTTP_NAME=<provider>
NEITH_SEARCH_API_KEY=<key>
```

## Run

```sh
mkdir -p var/run && chmod 700 var/run
docker compose --env-file .env -f deploy/search/compose.yaml up -d --build
python3 deploy/search/neith-search.py health --socket var/run/search.sock
python3 deploy/search/neith-search.py search --socket var/run/search.sock --q "beşiktaş maç programı"   # counts only; --show prints results
python3 deploy/search/neith-search.py fetch --socket var/run/search.sock --url https://example.com/      # sizes only; --show prints text
```

SearXNG runs as its image user (977) with a read-only root filesystem, no capabilities and tmpfs for its generated files; its secret is random per start. It has no published port: `docker compose ... port searxng 8080` prints nothing. Public search engines may rate-limit or block a metasearch instance; the engine list is broad on purpose so one blocked engine does not empty the results, and `NEITH_SEARCH_FALLBACK=http-api` can add a keyed API behind it.

## Tests

```sh
python3 -m unittest discover -s deploy/search/tests -v            # host, stdlib only, no network
docker build -t neith-search:latest deploy/search
docker run --rm --network none --user $(id -u):$(id -g) --read-only --tmpfs /tmp \
  --entrypoint python3 neith-search:latest -m unittest discover -s /opt/neith-search/tests -v
```
