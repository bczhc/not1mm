"""
CAT control via the ft710-ctl `server` daemon (pure-Rust keyer + rig CAT).

The rig frequency/mode comes from ft710-ctl server's own CAT handling, so no
flrig / rigctl / rigctld is needed.
"""

import logging

from not1mm.lib.cat_interface import CAT
from not1mm.lib.radio_cw_keyer import RadioCwKeyer

if __name__ == "__main__":
    print("I'm not the program you are looking for.")

logger = logging.getLogger("cat_radioserver")


class RadioServerCAT(CAT):
    """CAT control via ft710-ctl server."""

    def __init__(self, host: str, port: int) -> None:
        super().__init__(host, port)
        self.interface = "radioserver"
        self.client = RadioCwKeyer(host, port)
        self.online = self.client.get_freq() != ""

    def get_vfo(self) -> str:
        return self.client.get_freq()

    def get_mode(self) -> str:
        return self.client.get_mode()

    def get_bw(self) -> str:
        # bandwidth is not exposed over CAT yet; keep the last/default value.
        return ""

    def get_mode_list(self) -> list:
        return [
            "LSB",
            "USB",
            "CW-U",
            "CW-L",
            "FM",
            "AM",
            "RTTY-L",
            "RTTY-U",
            "DATA-L",
            "DATA-U",
        ]

    def get_ptt(self) -> str:
        return "0"
