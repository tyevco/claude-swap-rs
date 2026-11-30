"""Differential tests: the Python cswap and the Rust cswap, run on identical
sandbox homes against a loopback fake Anthropic API, must print the same
`--json` and leave the same files behind.

Runs inside the container `run.sh` starts (no network). Each scenario is a
list of steps; every `cswap` step runs once per implementation, each in its
own fresh home, and the outputs and resulting file trees are compared after
every step. Times and ages are masked; everything else must match.

    python3 difftest.py [-k NAME] [-v]
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timedelta, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from fake_api import FakeAPI  # noqa: E402

PY_CSWAP = os.environ.get("PY_CSWAP", "/work/py/bin/cswap")
PY_PYTHON = os.environ.get("PY_PYTHON", "/work/py/bin/python")
RS_CSWAP = os.environ.get("RS_CSWAP", "/work/target/debug/cswap")
IMPLS = {"py": PY_CSWAP, "rs": RS_CSWAP}

FAR_EXPIRY_MS = 4102444800000  # 2100-01-01
SCOPES = ["user:inference", "user:profile", "user:sessions:claude_code"]

ACCOUNTS = {
    "alice": {"email": "alice@example.com", "uuid": "uuid-alice", "org": "org-alice"},
    "bob": {"email": "bob@example.com", "uuid": "uuid-bob", "org": "org-bob"},
    "carol": {"email": "carol@example.com", "uuid": "uuid-carol", "org": "org-carol"},
    "dave": {"email": "dave@example.com", "uuid": "uuid-dave", "org": "org-dave"},
}

# ---------------------------------------------------------------------------
# Normalisation: mask what legitimately differs between two runs.

ISO_RE = re.compile(r"^\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(:\d{2}(\.\d+)?)?(Z|[+-]\d{2}:?\d{2})?$")
# Keys whose numeric value is a wall-clock time or a duration measured now.
TIME_KEY_RE = re.compile(
    r"(^|_)(at|ts|time|until|since|age|ago|expiresAt|fetchedAt|lastUpdated|added|"
    r"updatedAt|checkedAt|retryAt|nextAt|lastFetch\w*|lastAttempt\w*|lastSuccess\w*|"
    r"lastSwitch\w*|startedAt|takenAt|heldUntil|reservedUntil|leaseUntil|"
    r"\w*Seconds|\w*_seconds|\w*Ms|\w*At|\w*_at|\w*Age\w*|\w*_in)$",
    re.IGNORECASE,
)
EPOCH_RANGE = (1.5e9, 5e9)  # seconds
EPOCH_MS_RANGE = (1.5e12, 5e12)


def is_time_number(v) -> bool:
    if isinstance(v, bool) or not isinstance(v, (int, float)):
        return False
    return EPOCH_RANGE[0] <= v <= EPOCH_RANGE[1] or EPOCH_MS_RANGE[0] <= v <= EPOCH_MS_RANGE[1]


HOME_RE = re.compile(r"/work/cswap-diff-[^/]+/[^/]+/[^/\s\"']+")
DUR_RE = re.compile(r"^(\d+[dhms] ?)+$")
# Differ by build, not behaviour.
MASK_KEYS = {"swapVersion"}


def norm(obj, key: str = ""):
    if key in MASK_KEYS:
        return "<masked>"
    if isinstance(obj, dict):
        return {k: norm(v, k) for k, v in obj.items()}
    if isinstance(obj, list):
        return [norm(v, key) for v in obj]
    if isinstance(obj, str):
        if ISO_RE.match(obj):
            return "<time>"
        if DUR_RE.match(obj.strip()):
            return "<dur>"
        obj = HOME_RE.sub("<home>", obj)
        if obj.startswith("{") or obj.startswith("["):
            try:  # JSON stored as a string (credential backups, configs)
                return {"<json>": norm(json.loads(obj))}
            except ValueError:
                pass
        return obj
    if isinstance(obj, (int, float)) and not isinstance(obj, bool):
        if FAR_EXPIRY_MS == obj:
            return obj
        if TIME_KEY_RE.search(key) or is_time_number(obj):
            return "<num>"
    return obj


def norm_text(text: str) -> str:
    text = HOME_RE.sub("<home>", text)
    text = re.sub(r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(:\d{2}(\.\d+)?)?(Z|[+-]\d{2}:?\d{2})?", "<time>", text)
    text = re.sub(r"\b\d+[dhms]( \d+[dhms])*\b", "<dur>", text)
    return text


def parse_output(text: str):
    """JSON (or JSON Lines) when it parses, else masked text."""
    s = text.strip()
    if not s:
        return ""
    try:
        return {"json": norm(json.loads(s))}
    except ValueError:
        pass
    lines = s.splitlines()
    try:
        return {"jsonl": [norm(json.loads(line)) for line in lines]}
    except ValueError:
        return {"text": norm_text(s)}


SKIP_FILE = re.compile(r"(\.log(\.\d+)?$|/logs?/|\.lock$|\.lock/|__pycache__|\.tmp)")


def snapshot(home: Path) -> dict:
    files = {}
    for p in sorted(home.rglob("*")):
        rel = str(p.relative_to(home))
        if p.is_dir() or SKIP_FILE.search("/" + rel):
            continue
        if p.is_symlink():
            files[rel] = {"symlink": os.readlink(p)}
            continue
        raw = p.read_bytes()
        if p.suffix == ".enc":  # base64 of the credential JSON on Linux
            try:
                raw = base64.b64decode(raw, validate=True)
            except ValueError:
                pass
        try:
            files[rel] = {"json": norm(json.loads(raw))}
        except ValueError:
            files[rel] = {"text": norm_text(raw.decode("utf-8", "replace"))}
        mode = p.stat().st_mode & 0o777
        files[rel]["mode"] = oct(mode)
    return files


# ---------------------------------------------------------------------------
# Running.


class Sandbox:
    """One home plus the fake API it talks to."""

    def __init__(self, root: Path, name: str, usage: dict):
        self.home = root / name
        self.home.mkdir(parents=True)
        (self.home / ".claude").mkdir()
        now = datetime.now(timezone.utc).replace(minute=0, second=0, microsecond=0)
        resets = {
            "five_hour": (now + timedelta(hours=3)).isoformat(),
            "seven_day": (now + timedelta(days=4)).isoformat(),
        }
        accounts = {}
        for k, v in ACCOUNTS.items():
            u = usage.get(k, {})
            accounts[k] = {**v, "five": u.get("five", 10.0), "seven": u.get("seven", 20.0),
                           "status": u.get("status")}
        self.api = FakeAPI(accounts, resets)

    def env(self) -> dict:
        return {
            "HOME": str(self.home),
            "PATH": "/usr/local/bin:/usr/bin:/bin",
            "LANG": "C.UTF-8",
            "TZ": "UTC",
            "NO_COLOR": "1",
            "COLUMNS": "200",
            "CSWAP_TEST_API_ORIGIN": self.api.origin,
            "PYTHONPATH": str(HERE),
        }

    def run(self, impl: str, args: list[str], stdin: str | None = None, timeout=60):
        t0 = time.monotonic()
        p = subprocess.run(
            [IMPLS[impl], *args], input=stdin, capture_output=True, text=True,
            env=self.env(), cwd=self.home, timeout=timeout,
        )
        return p.returncode, p.stdout, p.stderr, time.monotonic() - t0

    def close(self):
        self.api.close()


def login_as(home: Path, who: str, *, expired: bool = False) -> None:
    """What `claude /login` leaves behind on Linux: the credential file and
    the `oauthAccount` block of `~/.claude.json` (other keys kept)."""
    a = ACCOUNTS[who]
    creds = {
        "claudeAiOauth": {
            "accessToken": f"at-{who}",
            "refreshToken": f"rt-{who}",
            "expiresAt": 1000 if expired else FAR_EXPIRY_MS,
            "scopes": SCOPES,
            "subscriptionType": "max",
            "rateLimitTier": "default_claude_max_20x",
        }
    }
    cred = home / ".claude" / ".credentials.json"
    cred.write_text(json.dumps(creds))
    cred.chmod(0o600)
    cfg_path = home / ".claude.json"
    cfg = json.loads(cfg_path.read_text()) if cfg_path.exists() else {
        "numStartups": 7, "theme": "dark", "projects": {"/work/app": {"allowedTools": []}},
    }
    cfg["oauthAccount"] = {
        "accountUuid": a["uuid"], "emailAddress": a["email"],
        "organizationUuid": a["org"], "organizationName": f"{who} org",
        "organizationRole": "admin", "displayName": who,
    }
    cfg_path.write_text(json.dumps(cfg, indent=2))


def write_settings(home: Path, settings: dict) -> None:
    root = home / ".local" / "share" / "claude-swap"
    root.mkdir(parents=True, exist_ok=True)
    (root / "settings.json").write_text(json.dumps(settings, indent=2))


# Steps: ("cswap", [args], {stdin, json, rs_only, expect}) or ("do", fn, label)
def C(*args, stdin=None, **kw):
    return ("cswap", list(args), {"stdin": stdin, **kw})


def DO(fn, label):
    return ("do", fn, label)


BASE_SETTINGS = {"updates": {"check": False}}


def three_accounts(extra_settings=None):
    s = {**BASE_SETTINGS, **(extra_settings or {})}
    return [
        DO(lambda h: write_settings(h, s), "settings"),
        DO(lambda h: login_as(h, "alice"), "login alice"),
        C("add"),
        DO(lambda h: login_as(h, "bob"), "login bob"),
        C("add"),
        DO(lambda h: login_as(h, "carol"), "login carol"),
        C("add"),
    ]


SCENARIOS: dict[str, dict] = {}


def scenario(name, usage=None):
    def deco(fn):
        SCENARIOS[name] = {"steps": fn, "usage": usage or {}}
        return fn
    return deco


@scenario("fresh-machine")
def _fresh():
    return [
        DO(lambda h: write_settings(h, BASE_SETTINGS), "settings"),
        C("list", "--json"),
        C("status", "--json"),
        C("switch", "--json"),
        C("config", "get", "autoswitch.threshold"),
        DO(lambda h: login_as(h, "alice"), "login alice"),
        C("status", "--json"),
        C("list", "--json"),
        C("add"),
        C("list", "--json"),
        C("status", "--json"),
    ]


@scenario("three-accounts-policy", usage={"alice": {"five": 30}, "bob": {"five": 50}, "carol": {"five": 5}})
def _policy():
    return three_accounts() + [
        C("list", "--json"),
        C("status", "--json"),
        C("alias", "1", "work"),
        C("alias", "bob@example.com", "home"),
        C("alias", "3", "work"),          # conflict
        C("alias", "3", "123"),           # invalid
        C("alias"),
        C("threshold", "home", "85"),
        C("threshold", "1", "150"),       # out of range
        C("threshold"),
        C("priority", "3", "2"),
        C("priority", "work", "x"),       # invalid
        C("priority"),
        C("disable", "3"),
        C("list", "--json"),
        C("enable", "3"),
        C("disable", "home"),
        C("config", "set", "autoswitch.threshold", "80"),
        C("config", "set", "autoswitch.threshold", "abc"),
        C("config", "get", "autoswitch.threshold"),
        C("config", "unset", "autoswitch.threshold"),
        C("config", "list", "--json"),
        C("list", "--json"),
        C("status", "--json"),
        C("alias", "1", "--unset"),
        C("threshold", "home", "--unset"),
        C("priority", "3", "--unset"),
        C("list", "--json"),
    ]


@scenario("switching", usage={"alice": {"five": 30}, "bob": {"five": 50}, "carol": {"five": 5}})
def _switching():
    return three_accounts() + [
        C("switch", "--json"),
        C("status", "--json"),
        C("switch", "2"),
        C("status", "--json"),
        C("switch", "alice@example.com", "--json"),
        C("switch", "9"),                 # no such account
        C("disable", "2"),
        C("switch", "--json"),
        C("switch", "--json"),
        C("switch", "2"),                 # disabled target
        C("enable", "2"),
        C("swap", "1", "3"),
        C("list", "--json"),
        C("move", "2", "5"),
        C("list", "--json"),
        C("move", "1", "5"),              # occupied
        C("switch", "5"),
        C("status", "--json"),
        C("remove", "3", stdin="y\n"),
        C("list", "--json"),
    ]


@scenario("usage-lines", usage={"alice": {"five": 92, "seven": 40}, "bob": {"five": 10, "seven": 96},
                                "carol": {"five": 20, "seven": 30}})
def _usage():
    return three_accounts({"autoswitch": {"threshold": 90}}) + [
        DO(lambda h: login_as(h, "alice"), "login alice again"),
        C("add"),
        C("list", "--json"),
        C("switch", "--json"),
        C("status", "--json"),
        C("switch", "--strategy", "best", "--json"),
        C("switch", "--strategy", "next-available", "--json"),
        C("threshold", "2", "99.9"),
        C("list", "--json"),
        C("switch", "--json"),
        C("switch", "--strategy", "best", "--json"),
        C("switch", "--strategy", "next-available", "--json"),
        C("status", "--json"),
    ]


@scenario("auto-once", usage={"alice": {"five": 97, "seven": 40}, "bob": {"five": 10, "seven": 30},
                              "carol": {"five": 99, "seven": 99}})
def _auto():
    return three_accounts({"autoswitch": {"threshold": 90}}) + [
        DO(lambda h: login_as(h, "alice"), "login alice again"),
        C("add"),
        C("auto", "--once", "--json", "--dry-run"),
        C("auto", "--once", "--json"),
        C("status", "--json"),
        C("auto", "--once", "--json"),
        C("list", "--json"),
    ]


@scenario("auto-all-over", usage={"alice": {"five": 97}, "bob": {"five": 98}, "carol": {"five": 99}})
def _auto_over():
    return three_accounts({"autoswitch": {"threshold": 90}}) + [
        C("auto", "--once", "--json"),
        C("status", "--json"),
    ]


@scenario("usage-errors", usage={"alice": {"status": 429}, "bob": {"status": 401}})
def _usage_errors():
    return three_accounts() + [
        C("list", "--json"),
        C("switch", "--json"),
        C("status", "--json"),
    ]


@scenario("token-refresh")
def _refresh():
    return three_accounts() + [
        DO(lambda h: login_as(h, "carol", expired=True), "carol token expired"),
        C("switch", "1"),
        C("list", "--json"),
        C("status", "--json"),
    ]


def _import_file(h: Path):
    src = h / "export.json"
    (h / ".claude" / ".credentials.json").unlink()
    (h / ".claude.json").unlink()
    shutil.rmtree(h / ".local" / "share" / "claude-swap")
    write_settings(h, BASE_SETTINGS)
    return src


@scenario("export-import")
def _export():
    return three_accounts() + [
        C("alias", "2", "home"),
        C("export", "-"),
        C("export", "--full", "-"),
        C("export", "export.json"),
        DO(_import_file, "wipe the machine"),
        C("import", "export.json"),
        C("list", "--json"),
        C("import", "export.json"),        # already present
        C("import", "export.json", "--force"),
        C("list", "--json"),
    ]


@scenario("rust-fallback", usage={"alice": {"five": 95}, "bob": {"five": 97}, "carol": {"five": 5}})
def _fallback():
    """Rust only: `fallback` has no Python equivalent."""
    return three_accounts({"autoswitch": {"threshold": 90}}) + [
        DO(lambda h: login_as(h, "alice"), "login alice again"),
        C("add"),
        C("fallback", "3", rs_only=True),
        C("list", "--json", rs_only=True,
          expect=lambda out: [a.get("fallback", False) for a in out["accounts"]] == [False, False, True]),
        # Every regular account is over the line: the fallback is used.
        # Every primary account is over its line: `best` and auto use it.
        C("switch", "--strategy", "best", rs_only=True),
        C("status", "--json", rs_only=True,
          expect=lambda out: out["active"]["number"] == 3),
        C("switch", "1", rs_only=True),
        C("auto", "--once", "--json", rs_only=True),
        C("status", "--json", rs_only=True,
          expect=lambda out: out["active"]["number"] == 3),
        # Plain rotation skips it.
        C("switch", "1", rs_only=True),
        C("switch", rs_only=True),
        C("switch", rs_only=True),
        C("status", "--json", rs_only=True,
          expect=lambda out: out["active"]["number"] == 1),
        C("fallback", "3", "--unset", rs_only=True),
        C("list", "--json", rs_only=True,
          expect=lambda out: not any(a.get("fallback") for a in out["accounts"])),
    ]


# ---------------------------------------------------------------------------


def run_scenario(name: str, spec: dict, root: Path, verbose: bool) -> list[str]:
    steps = spec["steps"]()
    boxes = {impl: Sandbox(root / name, impl, spec["usage"]) for impl in IMPLS}
    problems = []
    try:
        for i, (kind, what, opts) in enumerate(steps):
            if kind == "do":
                for b in boxes.values():
                    what(b.home)
                continue
            label = f"{name} step {i}: cswap {' '.join(what)}"
            if opts.get("rs_only"):
                code, out, err, _ = boxes["rs"].run("rs", what, opts.get("stdin"))
                if code != 0:
                    problems.append(f"{label}: rust exit {code}\n{out.strip()}\n{err.strip()}")
                    continue
                check = opts.get("expect")
                if check:
                    try:
                        ok = check(json.loads(out) if out.strip().startswith("{") else out)
                    except Exception as e:  # noqa: BLE001
                        ok, out = False, f"{out}\n{e!r}"
                    if not ok:
                        problems.append(f"{label}: expectation failed\n{out.strip()}")
                if verbose:
                    print(f"  ok {label}")
                continue
            results = {impl: b.run(impl, what, opts.get("stdin")) for impl, b in boxes.items()}
            (pc, po, pe, _), (rc, ro, re_, _) = results["py"], results["rs"]
            diffs = []
            if pc != rc:
                diffs.append(f"exit: py {pc} rs {rc}")
            pj, rj = parse_output(po), parse_output(ro)
            if pj != rj:
                diffs.append("stdout:\n" + side_by_side(pj, rj))
            ps, rs = snapshot(boxes["py"].home), snapshot(boxes["rs"].home)
            for f in sorted(set(ps) | set(rs)):
                if ps.get(f) != rs.get(f):
                    diffs.append(f"file {f}:\n" + side_by_side(ps.get(f), rs.get(f)))
            if diffs:
                problems.append(f"{label}\n  py stderr: {pe.strip()[:400]}\n  rs stderr: {re_.strip()[:400]}\n"
                                + "\n".join(diffs))
            if verbose:
                print(f"  {'DIFF' if diffs else 'ok'} {label} (exit {pc})")
                if os.environ.get("SHOW"):
                    print(po, pe, ro, re_, sep="\n---\n")
    finally:
        for b in boxes.values():
            b.close()
    return problems


def side_by_side(a, b) -> str:
    sa = json.dumps(a, indent=1, sort_keys=False, default=str).splitlines()
    sb = json.dumps(b, indent=1, sort_keys=False, default=str).splitlines()
    import difflib
    return "\n".join("    " + l for l in difflib.unified_diff(sa, sb, "py", "rs", n=2, lineterm=""))


# ---------------------------------------------------------------------------
# Interleaving: one home, the two implementations taking turns.


def interleave(root: Path, verbose: bool) -> list[str]:
    """Each step runs through the implementation named first; the same steps
    through Python alone are the reference. Outputs and files must match."""
    plan = [
        ("py", DO(lambda h: write_settings(h, BASE_SETTINGS), "settings")),
        ("py", DO(lambda h: login_as(h, "alice"), "login alice")),
        ("py", C("add")),
        ("py", DO(lambda h: login_as(h, "bob"), "login bob")),
        ("rs", C("add")),
        ("py", DO(lambda h: login_as(h, "carol"), "login carol")),
        ("py", C("add")),
        ("rs", C("alias", "2", "home")),
        ("py", C("threshold", "home", "70")),
        ("rs", C("list", "--json")),
        ("py", C("switch", "--json")),
        ("rs", C("switch", "--json")),
        ("py", C("disable", "1")),
        ("rs", C("status", "--json")),
        ("rs", C("swap", "2", "3")),
        ("py", C("list", "--json")),
        ("rs", C("switch", "1")),
        ("py", C("enable", "1")),
        ("rs", C("switch", "1")),
        ("py", C("status", "--json")),
        ("rs", C("export", "-")),
        ("py", C("config", "set", "autoswitch.threshold", "85")),
        ("rs", C("config", "get", "autoswitch.threshold")),
        ("rs", C("move", "3", "4")),
        ("py", C("list", "--json")),
    ]
    mixed = Sandbox(root / "interleave", "mixed", {})
    ref = Sandbox(root / "interleave", "ref", {})
    problems = []
    try:
        for i, (impl, (kind, what, opts)) in enumerate(plan):
            if kind == "do":
                what(mixed.home)
                what(ref.home)
                continue
            label = f"interleave step {i}: {impl} cswap {' '.join(what)}"
            mc, mo, me, _ = mixed.run(impl, what)
            rc, ro, re_, _ = ref.run("py", what)
            diffs = []
            if mc != rc:
                diffs.append(f"exit: mixed {mc} python-only {rc}")
            if parse_output(mo) != parse_output(ro):
                diffs.append("stdout:\n" + side_by_side(parse_output(ro), parse_output(mo)))
            ms, rs = snapshot(mixed.home), snapshot(ref.home)
            for f in sorted(set(ms) | set(rs)):
                if ms.get(f) != rs.get(f):
                    diffs.append(f"file {f}:\n" + side_by_side(rs.get(f), ms.get(f)))
            if diffs:
                problems.append(f"{label}\n  stderr: {me.strip()[:400]}\n" + "\n".join(diffs))
            if verbose:
                print(f"  {'DIFF' if diffs else 'ok'} {label}")
    finally:
        mixed.close()
        ref.close()
    return problems


# ---------------------------------------------------------------------------
# Locks: Python holds a lock, Rust must wait for it rather than run through.

HOLD_SCRIPT = r"""
import sys, time
from pathlib import Path
which, secs = sys.argv[1], float(sys.argv[2])
if which == "cswap":
    from claude_swap.locking import FileLock
    from claude_swap.paths import get_backup_root
    ctx = FileLock(get_backup_root() / ".lock")
elif which == "credentials":
    from claude_swap.claude_locks import claude_credentials_lock
    ctx = claude_credentials_lock()
else:
    from claude_swap.claude_locks import claude_config_lock
    ctx = claude_config_lock()
with ctx:
    print("held", flush=True)
    time.sleep(secs)
"""


def locks(root: Path, verbose: bool) -> list[str]:
    problems = []
    box = Sandbox(root / "locks", "home", {})
    try:
        for step in three_accounts():
            kind, what, opts = step
            if kind == "do":
                what(box.home)
            else:
                code, _, err, _ = box.run("py", what)
                if code:
                    return [f"locks: setup failed: {err}"]
        target = 1
        for which in ("cswap", "credentials", "config"):
            hold = 3.0
            holder = subprocess.Popen(
                [PY_PYTHON, "-c", HOLD_SCRIPT, which, str(hold)], env=box.env(),
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            )
            line = holder.stdout.readline()
            if line.strip() != "held":
                problems.append(f"locks/{which}: holder failed: {holder.stderr.read()}")
                continue
            t0 = time.monotonic()
            code, out, err, took = box.run("rs", ["switch", str(target), "--json"])
            holder.wait()
            ok = code == 0 and took >= hold - 0.5
            if verbose:
                print(f"  {'ok' if ok else 'FAIL'} locks: python holds {which}; rust switch "
                      f"waited {took:.1f}s, exit {code}")
            if not ok:
                problems.append(f"locks/{which}: rust switch exit {code} after {took:.1f}s "
                                f"(python held it {hold}s)\n{out}{err}")
            target = 2 if target == 1 else 1
    finally:
        box.close()
    return problems


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("-k", default="", help="run scenarios whose name contains this")
    ap.add_argument("-v", action="store_true")
    ap.add_argument("--keep", action="store_true", help="keep the sandbox homes")
    args = ap.parse_args()
    root = Path(tempfile.mkdtemp(prefix="cswap-diff-", dir=os.environ.get("DIFF_TMP")))
    problems: list[str] = []
    for name, spec in SCENARIOS.items():
        if args.k in name:
            if args.v:
                print(name)
            problems += run_scenario(name, spec, root, args.v)
    if args.k in "interleave":
        problems += interleave(root, args.v)
    if args.k in "locks":
        problems += locks(root, args.v)
    if not args.keep:
        shutil.rmtree(root, ignore_errors=True)
    else:
        print(f"homes kept in {root}")
    for p in problems:
        print("=" * 78)
        print(p)
    print(f"\n{len(problems)} difference(s)")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
