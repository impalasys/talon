"""Own the mock LLM listener before reporting it ready to a test suite."""

from contextlib import contextmanager
import errno
import socket
import threading
import time

import uvicorn


@contextmanager
def running_mock_llm(port: int, *, reuse: bool = False):
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            # Bind the exact address used by clients. A wildcard listener can
            # coexist with a specific-address listener on macOS and route
            # loopback requests to the other suite instead of this mock.
            listener.bind(("127.0.0.1", port))
        except OSError as error:
            if error.errno != errno.EADDRINUSE or not reuse:
                raise RuntimeError(f"Mock LLM port {port} is already in use or cannot be bound") from error
            # Local pytest may deliberately reuse a manually started mock.
            with socket.create_connection(("127.0.0.1", port), timeout=1):
                yield f"http://127.0.0.1:{port}"
            return
        listener.listen(128)
        address = f"http://127.0.0.1:{listener.getsockname()[1]}"
        server = uvicorn.Server(uvicorn.Config(
            "mock_llm:app", log_level="info", timeout_graceful_shutdown=1,
        ))
        thread = threading.Thread(target=server.run, kwargs={"sockets": [listener]}, daemon=True)
        thread.start()
        try:
            deadline = time.monotonic() + 10
            while not server.started:
                if not thread.is_alive() or time.monotonic() >= deadline:
                    raise RuntimeError(f"Mock LLM failed to start at {address}")
                time.sleep(0.05)
            yield address
        finally:
            server.should_exit = True
            thread.join(timeout=5)
            if thread.is_alive():
                raise RuntimeError(f"Mock LLM failed to stop at {address}")
