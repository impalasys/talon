from pathlib import Path
from types import SimpleNamespace
from typing import Any
import socket
import subprocess
import sys

import pytest
import requests

import conftest
from e2e import stack
from e2e.mock_server import running_mock_llm


def test_conftest_binary_helpers_cover_candidate_and_path_resolution(monkeypatch: Any, tmp_path: Path) -> None:
    # Verify the binary lookup helpers try expected filename variants and fall
    # back to the system PATH when local artifacts are absent.
    assert list(conftest.binary_candidates("talon_server")) == [
        "talon_server",
        "talon-server",
    ]
    assert list(conftest.binary_candidates("talon-worker")) == [
        "talon-worker",
        "talon_worker",
    ]

    monkeypatch.delenv("BUILD_WORKSPACE_DIRECTORY", raising=False)
    monkeypatch.setattr(stack, "get_runfile_binary_path", lambda name: None)
    monkeypatch.setattr(stack, "REPO_ROOT", tmp_path)
    monkeypatch.setattr(conftest.shutil, "which", lambda name: f"/usr/bin/{name}")
    assert conftest.get_binary_path("talon_server") == "/usr/bin/talon_server"


def test_standalone_bazel_binary_lookup(monkeypatch: Any, tmp_path: Path) -> None:
    binary = tmp_path / "bazel-bin" / "talon-server"
    binary.parent.mkdir()
    binary.touch()
    monkeypatch.setattr(stack, "REPO_ROOT", tmp_path)
    monkeypatch.setattr(stack, "get_runfile_binary_path", lambda name: None)
    monkeypatch.delenv("BUILD_WORKSPACE_DIRECTORY", raising=False)
    assert stack.get_binary_path("talon_server") == str(binary)

    # bazel run can start outside the source tree and supplies the workspace.
    monkeypatch.setattr(stack, "REPO_ROOT", tmp_path / "other")
    monkeypatch.setenv("BUILD_WORKSPACE_DIRECTORY", str(tmp_path))
    assert stack.get_binary_path("talon_server") == str(binary)


def test_standalone_bazel_runfiles_lookup(monkeypatch: Any, tmp_path: Path) -> None:
    binary = tmp_path / "talon-server"
    binary.touch()
    manifest = SimpleNamespace(
        CurrentRepository=lambda: "",
        Rlocation=lambda name: str(binary) if name == "_main/talon-server" else None,
    )
    monkeypatch.setattr(stack, "runfiles", SimpleNamespace(Create=lambda: manifest))
    assert stack.get_runfile_binary_path("talon_server") == str(binary)


def test_mock_cannot_reuse_another_suites_listener() -> None:
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        with pytest.raises(RuntimeError, match="already in use"):
            with running_mock_llm(listener.getsockname()[1]):
                pytest.fail("Attached to another suite's mock")


def test_manual_mock_reuse_does_not_close_its_listener() -> None:
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        port = listener.getsockname()[1]
        with running_mock_llm(port, reuse=True) as address:
            assert address == f"http://127.0.0.1:{port}"
        with socket.create_connection(("127.0.0.1", port), timeout=1):
            pass


def test_concurrent_mock_processes_have_independent_control_state(tmp_path: Path) -> None:
    # Run the same server helper as pytest and Playwright in separate processes.
    # Blocking one suite's mock must not affect any concurrent suite's requests.
    script = """from e2e.mock_server import running_mock_llm
with running_mock_llm(0) as address:
    print(address, flush=True)
    input()
"""
    processes = []
    with (tmp_path / "mock-servers.log").open("w+") as log:
        try:
            for _ in range(2):
                processes.append(subprocess.Popen(
                    [sys.executable, "-c", script], stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE, stderr=log, text=True,
                ))
            addresses = [process.stdout.readline().strip() for process in processes]
            assert all(address.startswith("http://127.0.0.1:") for address in addresses)
            assert addresses[0] != addresses[1]
            response = requests.post(
                addresses[0] + "/__control/block_stream_after_chunks",
                json={"chunks": 1}, timeout=5,
            )
            response.raise_for_status()
            first = requests.get(addresses[0] + "/__control/state", timeout=5).json()
            second = requests.get(addresses[1] + "/__control/state", timeout=5).json()
            assert first["block_after_chunks"] == 1
            assert second["block_after_chunks"] is None
            for process in processes:
                process.communicate("\n", timeout=10)
                assert process.returncode == 0
        finally:
            for process in processes:
                if process.poll() is None:
                    process.terminate()
                process.communicate(timeout=10)
