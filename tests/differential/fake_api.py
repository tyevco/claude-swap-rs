"""A loopback fake of the Anthropic endpoints cswap calls: token refresh,
OAuth profile and usage. Answers come from a table of accounts keyed by
access token; refresh hands out deterministic new tokens, so two runs from
the same state see the same tokens."""

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class FakeAPI:
    def __init__(self, accounts, resets):
        # accounts: id -> {"email", "uuid", "org", "five", "seven", "status"}
        self.accounts = accounts
        self.resets = resets  # {"five_hour": iso, "seven_day": iso}
        self.tokens = {f"at-{a}": a for a in accounts}
        self.refresh = {f"rt-{a}": a for a in accounts}
        self.generation = {a: 0 for a in accounts}
        self.log = []
        self.lock = threading.Lock()
        api = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def _reply(self, status, body, headers=()):
                data = json.dumps(body).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                for k, v in headers:
                    self.send_header(k, v)
                self.end_headers()
                self.wfile.write(data)

            def _account(self):
                auth = self.headers.get("Authorization", "")
                token = auth.removeprefix("Bearer ").strip()
                with api.lock:
                    return api.tokens.get(token)

            def do_GET(self):
                with api.lock:
                    api.log.append(("GET", self.path))
                acct = self._account()
                if acct is None:
                    return self._reply(401, {"error": {"type": "authentication_error"}})
                a = api.accounts[acct]
                if a.get("status"):
                    return self._reply(a["status"], {"error": {"type": "error"}},
                                       [("Retry-After", "120")] if a["status"] == 429 else [])
                if self.path == "/api/oauth/profile":
                    return self._reply(200, {
                        "account": {"uuid": a["uuid"], "email": a["email"],
                                    "display_name": acct, "full_name": acct},
                        "organization": {"uuid": a["org"], "name": f"{acct} org",
                                         "organization_type": "claude_max",
                                         "billing_type": "stripe_subscription",
                                         "rate_limit_tier": "default_claude_max_20x",
                                         "subscription_status": "active"},
                    })
                if self.path == "/api/oauth/usage":
                    return self._reply(200, {
                        "five_hour": {"utilization": a["five"], "resets_at": api.resets["five_hour"]},
                        "seven_day": {"utilization": a["seven"], "resets_at": api.resets["seven_day"]},
                        "seven_day_opus": None,
                        "seven_day_sonnet": None,
                        "extra_usage": None,
                    })
                return self._reply(404, {"error": {"type": "not_found_error"}})

            def do_POST(self):
                length = int(self.headers.get("Content-Length") or 0)
                body = json.loads(self.rfile.read(length) or b"{}")
                with api.lock:
                    api.log.append(("POST", self.path))
                if self.path != "/v1/oauth/token":
                    return self._reply(404, {"error": {"type": "not_found_error"}})
                with api.lock:
                    acct = api.refresh.pop(body.get("refresh_token"), None)
                    if acct is None:
                        return self._reply(400, {"error": "invalid_grant"})
                    api.generation[acct] += 1
                    g = api.generation[acct]
                    at, rt = f"at-{acct}-r{g}", f"rt-{acct}-r{g}"
                    api.tokens[at] = acct
                    api.refresh[rt] = acct
                return self._reply(200, {
                    "access_token": at, "refresh_token": rt, "expires_in": 28800,
                    "token_type": "Bearer",
                    "scope": "user:inference user:profile user:sessions:claude_code",
                })

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.origin = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()
