#!/usr/bin/env bash
# Black-box security matrix against a temporary proxied instance.
#
# Verifies the trust layer the way an attacker would see it: local owner vs remote
# tokens, missing/incorrect proxy proof, https enforcement, Host/Origin checks,
# capability denials, revoked tokens and the per-principal operation budget.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${ROOT}" || exit 1
BIN="${ROOT}/target/debug/gswiki"
[[ -x "${BIN}" ]] || cargo build -q -p gswiki

WORK="$(mktemp -d)"
PORT=$((19500 + RANDOM % 400))
SERVER_PID=""
FAILURES=()
PASSES=0
cleanup() {
  [[ -n "${SERVER_PID}" ]] && kill -TERM "${SERVER_PID}" 2>/dev/null
  rm -rf "${WORK}"
}
trap cleanup EXIT

"${BIN}" init --root "${WORK}/data" >/dev/null
"${BIN}" showcase --root "${WORK}/data" >/dev/null

token() {
  "${BIN}" token create --root "${WORK}/data" --label "$1" --scope "$2" 2>/dev/null \
    | python3 -c 'import json,sys; print(json.load(sys.stdin)["plaintext"])'
}
READ_TOKEN="$(token read-only read)"
SEARCH_TOKEN="$(token search read,search)"
ADMIN_TOKEN="$(token admin admin)"
REVOKE_TOKEN="$(token revoke-me read)"
REVOKE_ID="$("${BIN}" token list --root "${WORK}/data" \
  | python3 -c 'import json,sys
tokens = json.load(sys.stdin)
print(next(t["token_id"] for t in tokens if t["label"] == "revoke-me"))')"
"${BIN}" token revoke --root "${WORK}/data" "${REVOKE_ID}" >/dev/null

GSWIKI_TRUSTED_PROXY_SECRET=proxytest \
GSWIKI_ALLOWED_HOSTS="127.0.0.1,localhost,wiki.lan" \
GSWIKI_REMOTE_OPS_PER_MINUTE=2 \
GSWIKI_BROWSER_SESSION=1 \
  "${BIN}" serve --root "${WORK}/data" --listen "127.0.0.1:${PORT}" >"${WORK}/server.log" 2>&1 &
SERVER_PID=$!
for _ in $(seq 1 150); do
  curl -sf "http://127.0.0.1:${PORT}/api/v1/health" >/dev/null 2>&1 && break
  sleep 0.2
done

BASE="http://127.0.0.1:${PORT}/api/v1"
PROXY=( -H "X-GSWIKI-PROXY: proxytest" -H "X-Forwarded-For: 192.168.31.77" -H "X-Forwarded-Proto: https" -H "Host: localhost" )
status() {
  curl -s -o "${WORK}/body" -w '%{http_code}' "$@" 2>/dev/null
}
check() {
  local name="$1" expected="$2" actual="$3" needle="${4:-}"
  if [[ "${actual}" == "${expected}" ]]; then
    if [[ -n "${needle}" ]] && ! grep -q "${needle}" "${WORK}/body"; then
      FAILURES+=("${name}: body did not contain ${needle}")
      printf 'FAIL %-32s %s (body mismatch)\n' "${name}" "${actual}"
      return
    fi
    PASSES=$((PASSES + 1))
    printf 'ok   %-32s %s\n' "${name}" "${actual}"
  else
    FAILURES+=("${name}: expected ${expected}, got ${actual}")
    printf 'FAIL %-32s expected %s got %s\n' "${name}" "${expected}" "${actual}"
  fi
}
remote() {
  local token="$1"; shift
  status "${PROXY[@]}" -H "Authorization: Bearer ${token}" "$@"
}

check "local health" 200 "$(status "${BASE}/health")"
check "local search" 200 "$(status -X POST "${BASE}/search" -H 'Content-Type: application/json' -d '{"query":"知识","limit":2}')"
# Loopback is a network location, not an identity: on a shared machine every other
# account can open a loopback socket. An anonymous local caller may read and search;
# writing and administering require the owner credential. Each request below is a
# valid one that would succeed without the check, so a 403 proves the check ran.
check "local write without credential" 403 "$(status -X POST "${BASE}/fs/write" -H 'Content-Type: application/json' -d '{"path":"/proposals/local-probe.md","content":"local probe"}')" EPERM
check "local admin without credential" 403 "$(status -X POST "${BASE}/jobs" -H 'Content-Type: application/json' -d '{"kind":"reproject"}')" EPERM
check "local settings without credential" 403 "$(status "${BASE}/settings/models")" EPERM
check "remote read stats" 200 "$(remote "${READ_TOKEN}" "${BASE}/stats")"
check "remote search without capability" 403 "$(remote "${READ_TOKEN}" -X POST "${BASE}/search" -H 'Content-Type: application/json' -d '{"query":"知识","limit":2}')" EPERM
check "remote search with capability" 200 "$(remote "${SEARCH_TOKEN}" -X POST "${BASE}/search" -H 'Content-Type: application/json' -d '{"query":"知识","limit":2}')"
check "remote write without capability" 403 "$(remote "${SEARCH_TOKEN}" -X POST "${BASE}/fs/write" -H 'Content-Type: application/json' -d '{"path":"/x.md","content":"x"}')" EPERM
check "remote settings requires admin" 403 "$(remote "${SEARCH_TOKEN}" "${BASE}/settings/models")" EPERM
check "remote jobs requires admin" 403 "$(remote "${SEARCH_TOKEN}" -X POST "${BASE}/jobs" -H 'Content-Type: application/json' -d '{"kind":"reproject"}')" EPERM
check "invalid bearer rejected" 401 "$(remote "gswiki_invalid" "${BASE}/stats")"
check "revoked bearer rejected" 401 "$(remote "${REVOKE_TOKEN}" "${BASE}/stats")"
check "missing bearer rejected" 401 "$(status "${PROXY[@]}" "${BASE}/stats")"
check "wrong proxy proof rejected" 403 "$(status -H 'X-GSWIKI-PROXY: wrong' -H 'X-Forwarded-For: 192.168.31.77' -H 'X-Forwarded-Proto: https' -H 'Host: localhost' "${BASE}/stats")" EPROXY
check "public host without proof rejected" 403 "$(status -H 'Host: wiki.lan' "${BASE}/stats")" EPROXY
check "proxied non-https rejected" 403 "$(status -H 'X-GSWIKI-PROXY: proxytest' -H 'X-Forwarded-For: 192.168.31.77' -H 'X-Forwarded-Proto: http' -H 'Host: localhost' "${BASE}/stats")" EPROXY
# In proxied mode a public Host arriving without the proxy proof is rejected before the
# allowlist is consulted: the proof check is the outer boundary.
check "unknown host rejected" 403 "$(status -H 'Host: evil.example' "${BASE}/stats")" EPROXY
check "bad origin on mutation rejected" 403 "$(status -X POST "${BASE}/fs/write" -H 'Origin: http://evil.example' -H 'Content-Type: application/json' -d '{"path":"/x.md","content":"x"}')" EORIGIN

# Budget: two admin operations pass, the third is 429; the local owner is not budgeted.
check "remote job 1" 202 "$(remote "${ADMIN_TOKEN}" -X POST "${BASE}/jobs" -H 'Content-Type: application/json' -d '{"kind":"reproject"}')"
check "remote job 2" 202 "$(remote "${ADMIN_TOKEN}" -X POST "${BASE}/jobs" -H 'Content-Type: application/json' -d '{"kind":"reproject"}')"
check "remote job 3 over budget" 429 "$(remote "${ADMIN_TOKEN}" -X POST "${BASE}/jobs" -H 'Content-Type: application/json' -d '{"kind":"reproject"}')" retry_after_seconds
OWNER_TOKEN="$(cat "${WORK}/data/owner.token" 2>/dev/null)"
if [[ -z "${OWNER_TOKEN}" ]]; then
  FAILURES+=("owner.token was not minted at startup")
  printf 'FAIL %-32s missing owner.token\n' "owner credential"
else
  PASSES=$((PASSES + 1))
  printf 'ok   %-32s present\n' "owner credential"
fi
check "local owner write" 200 "$(status -H "Authorization: Bearer ${OWNER_TOKEN}" -X POST "${BASE}/fs/write" -H 'Content-Type: application/json' -d '{"path":"/proposals/owner-probe.md","content":"owner probe"}')"
check "local owner job not budgeted" 202 "$(status -H "Authorization: Bearer ${OWNER_TOKEN}" -X POST "${BASE}/jobs" -H 'Content-Type: application/json' -d '{"kind":"reproject"}')"

# Browser session: token -> HttpOnly cookie -> CSRF-protected mutations -> logout.
LOGIN_HEADERS="${WORK}/login.headers"
LOGIN_BODY="${WORK}/login.body"
login_status=$(curl -s -D "${LOGIN_HEADERS}" -o "${LOGIN_BODY}" -w '%{http_code}' -X POST "${BASE}/session" \
  "${PROXY[@]}" -H 'Content-Type: application/json' -d "{\"token\":\"${SEARCH_TOKEN}\"}")
check "browser session login" 200 "${login_status}"
SESSION_COOKIE=$(grep -i '^set-cookie:' "${LOGIN_HEADERS}" | sed -E 's/.*gswiki_session=([^;]+).*/\1/' | tr -d '\r')
CSRF_SECRET=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["csrf_secret"])' "${LOGIN_BODY}")
if grep -qi 'HttpOnly' "${LOGIN_HEADERS}" && grep -qi 'SameSite=Strict' "${LOGIN_HEADERS}"; then
  PASSES=$((PASSES + 1)); printf 'ok   %-32s %s\n' "session cookie attributes" "HttpOnly/SameSite"
else
  FAILURES+=("session cookie attributes missing"); printf 'FAIL %-32s\n' "session cookie attributes"
fi
if [[ -n "${SESSION_COOKIE}" && -n "${CSRF_SECRET}" ]]; then
  PASSES=$((PASSES + 1)); printf 'ok   %-32s %s\n' "session login returns cookie+csrf" "ok"
else
  FAILURES+=("session login did not return cookie or csrf secret"); printf 'FAIL %-32s\n' "session login payload"
fi
check "cookie read stats" 200 "$(status "${PROXY[@]}" -H "Cookie: gswiki_session=${SESSION_COOKIE}" "${BASE}/stats")"
check "cookie mutation without csrf" 403 "$(status "${PROXY[@]}" -H "Cookie: gswiki_session=${SESSION_COOKIE}" -X POST "${BASE}/search" -H 'Content-Type: application/json' -d '{"query":"知识","limit":2}')" ECSRF
check "cookie mutation with csrf" 200 "$(status "${PROXY[@]}" -H "Cookie: gswiki_session=${SESSION_COOKIE}" -H "X-GSWIKI-CSRF: ${CSRF_SECRET}" -X POST "${BASE}/search" -H 'Content-Type: application/json' -d '{"query":"知识","limit":2}')"
check "session info returns csrf" 200 "$(status "${PROXY[@]}" -H "Cookie: gswiki_session=${SESSION_COOKIE}" "${BASE}/session")" csrf_secret
check "invalid token login rejected" 401 "$(status -X POST "${BASE}/session" "${PROXY[@]}" -H 'Content-Type: application/json' -d '{"token":"gswiki_invalid"}')"
check "logout clears session" 200 "$(status -X DELETE "${BASE}/session" "${PROXY[@]}" -H "Cookie: gswiki_session=${SESSION_COOKIE}")"
check "cookie rejected after logout" 401 "$(status "${PROXY[@]}" -H "Cookie: gswiki_session=${SESSION_COOKIE}" "${BASE}/stats")"

printf '\nsecurity matrix: %d passed, %d failed\n' "${PASSES}" "${#FAILURES[@]}"
if [[ ${#FAILURES[@]} -gt 0 ]]; then
  printf '%s\n' "${FAILURES[@]}"
  exit 1
fi
