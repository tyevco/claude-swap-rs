"""Loaded by the Python cswap under test (via PYTHONPATH): sends every request
for Anthropic's origins to the loopback fake API in CSWAP_TEST_API_ORIGIN.

The Python version has no override of its own, so this rewrites the URL of
each `urllib.request.urlopen` call, which every endpoint goes through."""

import os
import urllib.request

_ORIGIN = os.environ.get("CSWAP_TEST_API_ORIGIN", "").rstrip("/")
_REAL = ("https://api.anthropic.com", "https://platform.claude.com")

if _ORIGIN:
    _urlopen = urllib.request.urlopen

    def _redirect(url, *args, **kwargs):
        req = url if isinstance(url, urllib.request.Request) else urllib.request.Request(url)
        for real in _REAL:
            if req.full_url.startswith(real):
                req.full_url = _ORIGIN + req.full_url[len(real):]
                break
        else:
            raise urllib.error.URLError(f"differential test: refusing {req.full_url}")
        kwargs.pop("context", None)
        return _urlopen(req, *args, **kwargs)

    urllib.request.urlopen = _redirect
