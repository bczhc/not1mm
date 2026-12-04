"""
ft710-ctl server client (keying + rig frequency).

Talks to the ft710-ctl `server` daemon (a pure-Rust TCP keyer + rig CAT daemon) over TCP.

Protocol (newline-terminated):
    <text>    -> send Morse; replies "OK" or "BUSY" (dropped while busy)
    \\status   -> replies "IDLE" or "BUSY"
    \\wpm <n>  -> set speed
    \\abort    -> stop current transmission
    \\freq     -> rig frequency in Hz
    \\mode     -> rig mode
"""

import logging
import socket
import threading

logger = logging.getLogger("radio_cw_keyer")


class RadioCwKeyer:
    """Minimal TCP client for the ft710-ctl server daemon."""

    def __init__(self, host: str = "127.0.0.1", port: int = 6789) -> None:
        self.host = host
        self.port = port
        self._sock = None
        self._wpm = None
        self._lock = threading.Lock()

    def _connect(self) -> bool:
        try:
            self._sock = socket.create_connection((self.host, self.port), timeout=2.0)
            self._sock.settimeout(2.0)
            if self._wpm is not None:
                # Re-apply the stored speed on every (re)connect so a daemon
                # started after not1mm still ends up at the right WPM.
                self._send_locked(f"\\wpm {self._wpm}")
            return True
        except OSError as exc:
            self._sock = None
            logger.info("radio-cw-keyer connect failed: %s", exc)
            return False

    def _send_locked(self, line: str) -> str:
        self._sock.sendall(line.encode() + b"\n")
        data = b""
        while b"\n" not in data:
            chunk = self._sock.recv(1024)
            if not chunk:
                break
            data += chunk
        return data.decode().strip()

    def _command(self, line: str) -> str:
        with self._lock:
            if self._sock is None and not self._connect():
                return ""
            try:
                return self._send_locked(line)
            except OSError as exc:
                logger.info("radio-cw-keyer error: %s", exc)
                self._sock = None
                return ""

    def send(self, text: str) -> str:
        """Send text. Returns "OK" (queued), "BUSY" (dropped), or "" (error)."""
        return self._command(text)

    def is_busy(self) -> bool:
        """True while the daemon is still keying a message."""
        return self._command("\\status") == "BUSY"

    def set_wpm(self, wpm: int) -> None:
        self._wpm = int(wpm)
        self._command(f"\\wpm {self._wpm}")

    def get_freq(self) -> str:
        """Rig frequency in Hz, or "" on error."""
        return self._command("\\freq")

    def get_mode(self) -> str:
        """Rig mode, or "" on error."""
        return self._command("\\mode")

    def abort(self) -> None:
        self._command("\\abort")

    def close(self) -> None:
        with self._lock:
            if self._sock is not None:
                try:
                    self._sock.close()
                except OSError:
                    pass
                self._sock = None
