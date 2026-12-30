"""Shared local static-asset server and Playwright helpers for UI test scripts."""

from __future__ import annotations

import contextlib
import functools
import http.server
import json
import os
import threading
from pathlib import Path
from typing import Iterable, Iterator, Type
from urllib.parse import urlparse

REPO_ROOT = Path(__file__).resolve().parent.parent
DIST_DIR = REPO_ROOT / "frontend" / "dist"


def make_spa_handler(
    *,
    spa_paths: Iterable[str] = (),
    spa_prefixes: Iterable[str] = (),
    strip_prefix: str | None = None,
) -> Type[http.server.SimpleHTTPRequestHandler]:
    """Return a quiet SimpleHTTPRequestHandler subclass for SPA or prefixed static sites."""
    exact_paths = frozenset(spa_paths)
    prefix_tuple = tuple(spa_prefixes)

    class SpaHandler(http.server.SimpleHTTPRequestHandler):
        def do_GET(self) -> None:
            if strip_prefix is not None:
                required = strip_prefix.rstrip("/") + "/"
                if not self.path.startswith(required):
                    self.send_error(404)
                    return
                self.path = self.path[len(strip_prefix.rstrip("/")) :]

            path = urlparse(self.path).path
            if path in exact_paths or (prefix_tuple and path.startswith(prefix_tuple)):
                self.path = "/index.html"

            try:
                super().do_GET()
            except (BrokenPipeError, ConnectionResetError):
                pass  # Reopening/navigating can cancel an in-flight static asset.

        def log_message(self, *_args: object) -> None:
            pass

    return SpaHandler


@contextlib.contextmanager
def serve_dist(
    directory: Path | str = DIST_DIR,
    *,
    spa_paths: Iterable[str] = (),
    spa_prefixes: Iterable[str] = (),
    strip_prefix: str | None = None,
    handler_cls: Type[http.server.SimpleHTTPRequestHandler] | None = None,
) -> Iterator[str]:
    """Serve static frontend assets on an ephemeral localhost port and yield the base URL."""
    cls = handler_cls or make_spa_handler(
        spa_paths=spa_paths,
        spa_prefixes=spa_prefixes,
        strip_prefix=strip_prefix,
    )
    server = http.server.ThreadingHTTPServer(
        ("127.0.0.1", 0),
        functools.partial(cls, directory=str(directory)),
    )
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        yield f"http://127.0.0.1:{server.server_port}"
    finally:
        server.shutdown()
        server.server_close()


async def fulfill_json(route: object, data: object, status: int = 200) -> None:
    """Fulfill a Playwright route with a JSON response."""
    await route.fulfill(  # type: ignore[attr-defined]
        status=status,
        content_type="application/json",
        body=json.dumps(data),
    )


def chromium_launch_kwargs(**extra: object) -> dict[str, object]:
    """Build Chromium launch kwargs honoring PLAYWRIGHT_CHROMIUM_EXECUTABLE if set."""
    kwargs: dict[str, object] = dict(extra)
    executable = os.environ.get("PLAYWRIGHT_CHROMIUM_EXECUTABLE")
    if executable and "executable_path" not in kwargs:
        kwargs["executable_path"] = executable
    return kwargs
