"""Tests for the 9A DX Contest (Croatian DX Contest) plugin."""

import importlib
import json
import tempfile
from pathlib import Path
from unittest.mock import patch

from PyQt6 import QtWidgets

from not1mm import fsutils
from not1mm.lib.database import DataBase
from not1mm.lib.new_contest import NewContest

plugin = importlib.import_module("not1mm.plugins.9a_dx")

_CTY_DATA = json.loads((fsutils.APP_DATA_PATH / "cty.json").read_text())


def _cty_lookup(call: str):
    """Minimal CTY lookup matching MainWindow.cty_lookup against cty.json."""
    call = (call or "").strip().upper()
    if not call:
        return None
    if call in _CTY_DATA:
        return {call: _CTY_DATA[call]}
    # Handle portable prefix like 9A/DL1ABC
    parts = call.split("/")
    candidates = [call]
    if len(parts) > 1:
        candidates.insert(0, min(parts, key=len))
    for cand in candidates:
        for length in range(len(cand), 0, -1):
            pfx = cand[:length]
            if pfx in _CTY_DATA:
                return {pfx: _CTY_DATA[pfx]}
    return None


class FakeWidget:
    """Minimal widget stand-in for UI/plugin testing."""

    def __init__(self, text=""):
        self._text = text
        self.visible = True
        self.accessible = ""

    def show(self):
        self.visible = True

    def hide(self):
        self.visible = False

    def text(self):
        return self._text

    def setText(self, text):  # pylint: disable=invalid-name
        self._text = text

    def setAccessibleName(self, name):  # pylint: disable=invalid-name
        self.accessible = name


class FakeMain:
    """Minimal MainWindow harness backed by a real SQLite DataBase."""

    def __init__(self, db: DataBase, station_call: str, sent_exchange: str):
        self.database = db
        self.cty_lookup = _cty_lookup
        self.field1 = FakeWidget()
        self.field2 = FakeWidget()
        self.field3 = FakeWidget()
        self.field4 = FakeWidget()
        self.snt_label = FakeWidget()
        self.exch_label = FakeWidget()
        self.callsign = FakeWidget()
        self.sent = FakeWidget("599")
        self.receive = FakeWidget("599")
        self.other_1 = FakeWidget()
        self.other_2 = FakeWidget()
        self.history_info = FakeWidget()
        self.inputs_dict = {
            self.callsign: "callsign",
            self.sent: "sent",
            self.receive: "receive",
            self.other_1: "other_1",
            self.other_2: "other_2",
        }
        self.current_widget = "callsign"
        self.pref = {"run_state": True, "contest": 1}
        self.esm_dict = {
            k: k for k in ("CQ", "EXCH", "QRZ", "AGN", "HISCALL", "MYCALL", "QSOB4")
        }
        self.station = {
            "Call": station_call,
            "GridSquare": "OM89",
            "Name": "Tester",
            "Country": "Testland",
        }
        self.contest_settings = {
            "SentExchange": sent_exchange,
            "OperatorCategory": "SINGLE-OP",
            "AssistedCategory": "NON-ASSISTED",
            "BandCategory": "ALL",
            "ModeCategory": "SSB+CW",
            "TransmitterCategory": "ONE",
            "OverlayCategory": "N/A",
            "PowerCategory": "LOW",
        }
        self.contact = db.empty_contact.copy()
        self.contact_is_dupe = 0
        self.green_buttons = []
        self.sent_keys = []
        self.messages = []
        self.log_window = None
        self.contest = plugin
        self._qso_seq = 0

    def restore_button_color(self, _button):
        pass

    def make_button_green(self, button):
        self.green_buttons.append(button)

    def process_function_key(self, button):
        self.sent_keys.append(button)

    def show_message_box(self, msg):
        self.messages.append(msg)

    def log_qso(
        self,
        call: str,
        exchange: str,
        freq_khz: float,
        band: float,
        mode: str,
        ts: str,
        rst_snt: str = "599",
        rst_rcv: str = "599",
    ) -> dict:
        """Simulate entering and logging a QSO through the plugin hooks."""
        self._qso_seq += 1
        self.contact = self.database.empty_contact.copy()
        self.callsign.setText(call)
        self.sent.setText(rst_snt)
        self.receive.setText(rst_rcv)
        self.other_1.setText("")
        self.other_2.setText("")

        cty = _cty_lookup(call)
        if cty:
            item = cty[next(iter(cty))]
            self.contact["CountryPrefix"] = item.get("primary_pfx", "")
            self.contact["Continent"] = item.get("continent", "")
            self.contact["ZN"] = int(item.get("itu", 0))

        # Check dupe before saving (dupe_type == 3)
        dupe_res = self.database.check_dupe_on_band_mode(call.upper(), band, mode)
        self.contact_is_dupe = 1 if dupe_res.get("isdupe", False) else 0

        # Simulate Space -> prefill -> user types/confirms exchange
        plugin.prefill(self)
        self.other_2.setText(exchange)

        self.contact["TS"] = ts
        self.contact["Call"] = call.upper()
        self.contact["StationPrefix"] = self.station["Call"]
        self.contact["ContestName"] = plugin.cabrillo_name
        self.contact["ContestNR"] = 1
        self.contact["Freq"] = freq_khz
        self.contact["QSXFreq"] = freq_khz
        self.contact["Band"] = band
        self.contact["Mode"] = mode
        self.contact["Operator"] = self.station["Call"]
        self.contact["ID"] = f"qso-{self._qso_seq:04d}"

        plugin.set_contact_vars(self)
        self.contact["Points"] = plugin.points(self)
        self.database.log_contact(self.contact)
        return dict(self.contact)

    def save_contact(self):
        self.log_qso(
            call=self.callsign.text(),
            exchange=self.other_2.text(),
            freq_khz=14025.0,
            band=14.0,
            mode="CW",
            ts="2026-12-19 15:00:00",
        )


def test_metadata_and_ui_loading():
    """Verify plugin constants, 34 counties, and NewContest UI integration."""
    assert plugin.name == "9A DX"
    assert plugin.cabrillo_name == "9A-DX"
    assert plugin.mode == "BOTH"
    assert plugin.dupe_type == 3
    assert plugin.advance_on_space == [True, True, True, True, True]
    assert len(plugin.COUNTIES_9A) == 34

    expected_counties = {
        "BJ", "BM", "CK", "DA", "DE", "DJ", "DU", "GS", "IM", "KA",
        "KC", "KR", "KT", "KZ", "MA", "NA", "NG", "OG", "OS", "PU",
        "PZ", "RI", "SB", "SI", "SK", "SL", "ST", "VK", "VT", "VU",
        "VZ", "ZD", "ZG", "ZU",
    }
    assert plugin.COUNTIES_9A == expected_counties

    app = QtWidgets.QApplication.instance() or QtWidgets.QApplication([])
    assert app is not None
    dlg = NewContest(fsutils.APP_DATA_PATH)
    items = [dlg.contest.itemText(i) for i in range(dlg.contest.count())]
    assert "9A DX" in items

    dlg.contest.setCurrentText("9A DX")
    mod_name = dlg.contest.currentText().lower().replace(" ", "_")
    assert mod_name == "9a_dx"
    assert importlib.import_module(f"not1mm.plugins.{mod_name}") is plugin
    assert dlg.exchange.placeholderText() == plugin.EXCHANGE_HINT
    # Verify edit_contest reverse mapping
    assert mod_name.upper().replace("_", " ") == "9A DX"


def test_interface_and_prefill():
    """Verify single exchange field and ITU prefill for non-9A vs blank for 9A."""
    with tempfile.TemporaryDirectory() as tmpdir:
        db = DataBase(str(Path(tmpdir) / "prefill.db"), fsutils.APP_DATA_PATH)
        db.current_contest = 1
        win = FakeMain(db, station_call="BG1ABC", sent_exchange="44")
        plugin.init_contest(win)

        assert win.field1.visible
        assert win.field2.visible
        assert not win.field3.visible
        assert win.field4.visible
        assert win.exch_label.text() == "County/ITU"
        assert win.next_field is win.other_2

        # Non-9A call -> prefills ITU zone
        win.callsign.setText("DL1ABC")
        win.contact = {"CountryPrefix": "DL", "ZN": 28}
        win.other_1.setText("")
        win.other_2.setText("")
        plugin.prefill(win)
        assert win.other_1.text() == "44"
        assert win.other_2.text() == "28"

        # 9A call -> does NOT prefill ITU zone (expects 2-letter county)
        win.callsign.setText("9A1A")
        win.contact = {"CountryPrefix": "9A", "ZN": 28}
        win.other_1.setText("")
        win.other_2.setText("")
        plugin.prefill(win)
        assert win.other_1.text() == "44"
        assert win.other_2.text() == ""

        # Portable 9A/DL1ABC -> also Croatia, no ITU prefill
        win.callsign.setText("9A/DL1ABC")
        win.contact = {"CountryPrefix": "9A", "ZN": 28}
        win.other_2.setText("")
        plugin.prefill(win)
        assert win.other_2.text() == ""


def test_scoring_non_9a_station():
    """Verify non-9A station QSO points across all bands + night bonus."""
    day_ts = "2026-12-19 15:00:00"
    night_ts = "2026-12-20 01:30:00"

    # Working 9A: 160/80/40m = 10, 20/15/10m = 6
    for band in (1.8, 3.5, 7.0):
        assert plugin.calculate_qso_points(False, "AS", True, "EU", band, day_ts) == 10
        assert plugin.calculate_qso_points(False, "AS", True, "EU", band, night_ts) == 12
    for band in (14.0, 21.0, 28.0):
        assert plugin.calculate_qso_points(False, "AS", True, "EU", band, day_ts) == 6
        assert plugin.calculate_qso_points(False, "AS", True, "EU", band, night_ts) == 8

    # Working different continent (DX): 160/80/40m = 6, 20/15/10m = 3
    for band in (1.8, 3.5, 7.0):
        assert plugin.calculate_qso_points(False, "AS", False, "EU", band, day_ts) == 6
        assert plugin.calculate_qso_points(False, "AS", False, "NA", band, night_ts) == 8
    for band in (14.0, 21.0, 28.0):
        assert plugin.calculate_qso_points(False, "AS", False, "EU", band, day_ts) == 3
        assert plugin.calculate_qso_points(False, "AS", False, "NA", band, night_ts) == 5

    # Working same continent (incl. own country, non-9A): 160/80/40m = 2, 20/15/10m = 1
    for band in (1.8, 3.5, 7.0):
        assert plugin.calculate_qso_points(False, "AS", False, "AS", band, day_ts) == 2
        assert plugin.calculate_qso_points(False, "AS", False, "AS", band, night_ts) == 4
    for band in (14.0, 21.0, 28.0):
        assert plugin.calculate_qso_points(False, "AS", False, "AS", band, day_ts) == 1
        assert plugin.calculate_qso_points(False, "AS", False, "AS", band, night_ts) == 3

    # Dupes and non-contest bands always 0 (even during night bonus)
    assert plugin.calculate_qso_points(False, "AS", True, "EU", 7.0, night_ts, is_dupe=True) == 0
    assert plugin.calculate_qso_points(False, "AS", True, "EU", 10.0, night_ts) == 0


def test_scoring_9a_station():
    """Verify 9A station QSO points across all bands + night bonus."""
    day_ts = "2026-12-19 15:00:00"
    night_ts = "2026-12-19 23:45:00"

    # Working 9A: all bands = 1
    for band in (1.8, 3.5, 7.0, 14.0, 21.0, 28.0):
        assert plugin.calculate_qso_points(True, "EU", True, "EU", band, day_ts) == 1
        assert plugin.calculate_qso_points(True, "EU", True, "EU", band, night_ts) == 3

    # Working EU (non-9A): 160/80m = 4; 40/20/15/10m = 2
    for band in (1.8, 3.5):
        assert plugin.calculate_qso_points(True, "EU", False, "EU", band, day_ts) == 4
        assert plugin.calculate_qso_points(True, "EU", False, "EU", band, night_ts) == 6
    for band in (7.0, 14.0, 21.0, 28.0):
        assert plugin.calculate_qso_points(True, "EU", False, "EU", band, day_ts) == 2
        assert plugin.calculate_qso_points(True, "EU", False, "EU", band, night_ts) == 4

    # Working non-EU (DX): 160/80m = 10; 40m = 8; 20/15/10m = 6
    for band in (1.8, 3.5):
        assert plugin.calculate_qso_points(True, "EU", False, "NA", band, day_ts) == 10
        assert plugin.calculate_qso_points(True, "EU", False, "AS", band, night_ts) == 12
    assert plugin.calculate_qso_points(True, "EU", False, "AS", 7.0, day_ts) == 8
    assert plugin.calculate_qso_points(True, "EU", False, "AS", 7.0, night_ts) == 10
    for band in (14.0, 21.0, 28.0):
        assert plugin.calculate_qso_points(True, "EU", False, "NA", band, day_ts) == 6
        assert plugin.calculate_qso_points(True, "EU", False, "AS", band, night_ts) == 8


def test_night_bonus_boundaries():
    """Verify UTC 23:00 - 04:59 night bonus boundary timestamps."""
    assert not plugin.is_night_bonus("2026-12-19 22:59:59")
    assert plugin.is_night_bonus("2026-12-19 23:00:00")
    assert plugin.is_night_bonus("2026-12-19 23:59:59")
    assert plugin.is_night_bonus("2026-12-20 00:00:00")
    assert plugin.is_night_bonus("2026-12-20 04:59:59")
    assert not plugin.is_night_bonus("2026-12-20 05:00:00")
    assert not plugin.is_night_bonus("")


def test_multipliers_and_exports_non_9a():
    """End-to-end test for non-9A station: mults per band/mode, dupes, recalc, ADIF, Cabrillo."""
    with tempfile.TemporaryDirectory() as tmpdir:
        db = DataBase(str(Path(tmpdir) / "non9a.db"), fsutils.APP_DATA_PATH)
        db.current_contest = 1
        win = FakeMain(db, station_call="BG1ABC", sent_exchange="44")
        plugin.init_contest(win)

        # 1) 20m CW, 9A1A (ZG), daytime -> 6 pts; M1=1 (ZG), M2=1 (9A)
        c1 = win.log_qso("9A1A", "ZG", 14025.0, 14.0, "CW", "2026-12-19 15:00:00")
        assert (c1["Points"], c1["IsMultiplier1"], c1["IsMultiplier2"]) == (6, 1, 1)

        # 2) 20m CW, 9A2B (ST), daytime -> 6 pts; M1=1 (ST new), M2=0 (9A dup)
        c2 = win.log_qso("9A2B", "ST", 14030.0, 14.0, "CW", "2026-12-19 15:05:00")
        assert (c2["Points"], c2["IsMultiplier1"], c2["IsMultiplier2"]) == (6, 1, 0)

        # 3) 20m CW, 9A3C (ZG), daytime -> 6 pts; M1=0 (ZG dup), M2=0 (9A dup)
        c3 = win.log_qso("9A3C", "ZG", 14032.0, 14.0, "CW", "2026-12-19 15:10:00")
        assert (c3["Points"], c3["IsMultiplier1"], c3["IsMultiplier2"]) == (6, 0, 0)

        # 4) 20m USB (PH), 9A1A (ZG), daytime -> 6 pts; M1=1 (new on PH), M2=1 (new on PH)
        c4 = win.log_qso("9A1A", "ZG", 14200.0, 14.0, "USB", "2026-12-19 15:15:00", "59", "59")
        assert (c4["Points"], c4["IsMultiplier1"], c4["IsMultiplier2"]) == (6, 1, 1)

        # 5) 20m SSB (same PH group as USB!), 9A4D (ZG) -> 6 pts; M1=0, M2=0
        c5 = win.log_qso("9A4D", "ZG", 14210.0, 14.0, "SSB", "2026-12-19 15:20:00", "59", "59")
        assert (c5["Points"], c5["IsMultiplier1"], c5["IsMultiplier2"]) == (6, 0, 0)

        # 6) 40m CW, 9A1A (ZG), NIGHT (23:30 UTC) -> 10 + 2 = 12 pts; M1=1, M2=1
        c6 = win.log_qso("9A1A", "ZG", 7025.0, 7.0, "CW", "2026-12-19 23:30:00")
        assert (c6["Points"], c6["IsMultiplier1"], c6["IsMultiplier2"]) == (12, 1, 1)

        # 7) 20m CW, DL1ABC (ITU 28), daytime -> 3 pts (AS->EU 20m); M1=1 (ITU 28), M2=1 (DL)
        c7 = win.log_qso("DL1ABC", "28", 14040.0, 14.0, "CW", "2026-12-19 16:00:00")
        assert (c7["Points"], c7["IsMultiplier1"], c7["IsMultiplier2"]) == (3, 1, 1)

        # 8) 20m CW, IT9XYZ (WAE Sicily, ITU 28), daytime -> 3 pts; M1=0 (ITU 28 dup), M2=1 (IT9 WAE!)
        c8 = win.log_qso("IT9XYZ", "28", 14042.0, 14.0, "CW", "2026-12-19 16:05:00")
        assert (c8["Points"], c8["IsMultiplier1"], c8["IsMultiplier2"]) == (3, 0, 1)

        # 9) 20m CW, K6GTE (ITU 06) and W1AW (ITU 6) -> leading zero normalized
        c9 = win.log_qso("K6GTE", "06", 14045.0, 14.0, "CW", "2026-12-19 16:10:00")
        assert (c9["Points"], c9["IsMultiplier1"], c9["IsMultiplier2"]) == (3, 1, 1)
        c10 = win.log_qso("W1AW", "6", 14046.0, 14.0, "CW", "2026-12-19 16:12:00")
        assert (c10["Points"], c10["IsMultiplier1"], c10["IsMultiplier2"]) == (3, 0, 0)

        # 10) 40m CW, JA1XYZ (same continent AS, ITU 45), NIGHT (02:00 UTC) -> 2 + 2 = 4 pts; M1=1, M2=1
        c11 = win.log_qso("JA1XYZ", "45", 7015.0, 7.0, "CW", "2026-12-20 02:00:00")
        assert (c11["Points"], c11["IsMultiplier1"], c11["IsMultiplier2"]) == (4, 1, 1)

        # 11) 20m CW, DUPE 9A1A (ZG), NIGHT -> 0 pts, 0 mults
        c12 = win.log_qso("9A1A", "ZG", 14025.0, 14.0, "CW", "2026-12-20 03:00:00")
        assert (c12["Points"], c12["IsMultiplier1"], c12["IsMultiplier2"]) == (0, 0, 0)

        # Expected totals:
        # Points = 6+6+6+6+6+12+3+3+3+3+4+0 = 58
        # Mults:
        #   DXCC/WAE: (14,CW,9A), (14,PH,9A), (7,CW,9A), (14,CW,DL), (14,CW,IT9), (14,CW,K), (7,CW,JA) = 7
        #   ITU:      (14,CW,28), (14,CW,6), (7,CW,45) = 3
        #   9A County:(14,CW,ZG), (14,CW,ST), (14,PH,ZG), (7,CW,ZG) = 4
        #   Total = 7 + 3 + 4 = 14
        assert plugin.show_mults(win, rtc=True) == (7, 3, 4)
        assert plugin.show_mults(win) == 14
        assert plugin.calc_score(win) == 58 * 14

        # Verify recalculate_mults matches live calculation exactly
        plugin.recalculate_mults(win)
        assert plugin.show_mults(win) == 14
        assert plugin.calc_score(win) == 58 * 14

        # Verify ADIF & Cabrillo export
        with patch.object(Path, "home", return_value=Path(tmpdir)):
            plugin.adif(win)
            plugin.cabrillo(win, "utf-8")

        adi_files = list(Path(tmpdir).glob("*.adi"))
        log_files = list(Path(tmpdir).glob("*.log"))
        assert len(adi_files) == 1
        assert len(log_files) == 1

        adi_text = adi_files[0].read_text()
        assert "<CONTEST_ID:5>9A-DX" in adi_text
        assert "<STX_STRING:2>44" in adi_text
        assert "<SRX_STRING:2>ZG" in adi_text
        assert "<SRX_STRING:2>28" in adi_text

        log_text = log_files[0].read_text()
        assert "CONTEST: 9A-DX" in log_text
        assert f"CLAIMED-SCORE: {58 * 14}" in log_text
        assert "QSO: 14025 CW 2026-12-19 1500 BG1ABC" in log_text
        assert "QSO: 14200 PH 2026-12-19 1515 BG1ABC" in log_text
        assert "END-OF-LOG:" in log_text


def test_multipliers_and_scoring_9a_station():
    """End-to-end test for 9A station: counties excluded from mults, DXCC/WAE + ITU per band/mode."""
    with tempfile.TemporaryDirectory() as tmpdir:
        db = DataBase(str(Path(tmpdir) / "9a_stn.db"), fsutils.APP_DATA_PATH)
        db.current_contest = 1
        win = FakeMain(db, station_call="9A1AA", sent_exchange="ZG")
        plugin.init_contest(win)

        # 1) 80m CW, 9A2B (ST) daytime -> 1 pt; M1=0 (9A stations don't get county mults!), M2=1 (9A DXCC)
        c1 = win.log_qso("9A2B", "ST", 3525.0, 3.5, "CW", "2026-12-19 18:00:00")
        assert (c1["Points"], c1["IsMultiplier1"], c1["IsMultiplier2"]) == (1, 0, 1)

        # 2) 80m CW, DL1ABC (ITU 28) daytime -> 4 pts (9A->EU 80m); M1=1 (ITU 28), M2=1 (DL)
        c2 = win.log_qso("DL1ABC", "28", 3530.0, 3.5, "CW", "2026-12-19 18:05:00")
        assert (c2["Points"], c2["IsMultiplier1"], c2["IsMultiplier2"]) == (4, 1, 1)

        # 3) 40m CW, JA1XYZ (ITU 45) NIGHT (00:30 UTC) -> 8 + 2 = 10 pts (9A->DX 40m + night); M1=1, M2=1
        c3 = win.log_qso("JA1XYZ", "45", 7010.0, 7.0, "CW", "2026-12-20 00:30:00")
        assert (c3["Points"], c3["IsMultiplier1"], c3["IsMultiplier2"]) == (10, 1, 1)

        # 4) 80m LSB (PH), DL1ABC (ITU 28) daytime -> 4 pts; M1=1 (new on PH), M2=1 (new on PH)
        c4 = win.log_qso("DL1ABC", "28", 3750.0, 3.5, "LSB", "2026-12-19 19:00:00", "59", "59")
        assert (c4["Points"], c4["IsMultiplier1"], c4["IsMultiplier2"]) == (4, 1, 1)

        # Points = 1 + 4 + 10 + 4 = 19
        # Mults: DXCC = (3.5,CW,9A), (3.5,CW,DL), (7.0,CW,JA), (3.5,PH,DL) = 4
        #        ITU  = (3.5,CW,28), (7.0,CW,45), (3.5,PH,28) = 3
        #        County = 0 (9A stations do not count 9A counties)
        assert plugin.show_mults(win, rtc=True) == (4, 3, 0)
        assert plugin.show_mults(win) == 7
        assert plugin.calc_score(win) == 19 * 7

        plugin.recalculate_mults(win)
        assert plugin.show_mults(win) == 7
        assert plugin.calc_score(win) == 19 * 7


def test_esm():
    """Verify Run and S&P ESM state transitions."""
    with tempfile.TemporaryDirectory() as tmpdir:
        db = DataBase(str(Path(tmpdir) / "esm.db"), fsutils.APP_DATA_PATH)
        db.current_contest = 1
        win = FakeMain(db, station_call="BG1ABC", sent_exchange="44")
        plugin.init_contest(win)

        # Run mode: empty exchange -> AGN
        win.pref["run_state"] = True
        win.callsign.setText("9A1A")
        win.other_2.setText("")
        win.sent_keys.clear()
        plugin.process_esm(win, new_focused_widget=win.other_2, with_enter=True)
        assert win.sent_keys == ["AGN"]

        # Run mode: valid exchange -> QRZ + LOGIT
        win.other_2.setText("ZG")
        win.sent_keys.clear()
        plugin.process_esm(win, new_focused_widget=win.other_2, with_enter=True)
        assert win.sent_keys == ["QRZ"]
        assert plugin.show_qso(win) == 1

        # S&P mode: callsign -> MYCALL; exchange -> EXCH + LOGIT
        win.pref["run_state"] = False
        win.callsign.setText("DL1ABC")
        win.sent_keys.clear()
        plugin.process_esm(win, new_focused_widget=win.callsign, with_enter=True)
        assert win.sent_keys == ["MYCALL"]

        win.other_2.setText("28")
        win.sent_keys.clear()
        plugin.process_esm(win, new_focused_widget=win.other_2, with_enter=True)
        assert win.sent_keys == ["EXCH"]
        assert plugin.show_qso(win) == 2


def test_realtime_exchange_red_highlight_and_nonblocking():
    """Verify real-time red hint on other_2 using real QLineEdit signals, lifecycle, and non-blocking save."""
    app = QtWidgets.QApplication.instance() or QtWidgets.QApplication([])
    assert app is not None

    with tempfile.TemporaryDirectory() as tmpdir:
        db = DataBase(str(Path(tmpdir) / "highlight.db"), fsutils.APP_DATA_PATH)
        db.current_contest = 1
        win = FakeMain(db, station_call="BG1ABC", sent_exchange="44")
        # Use real Qt QLineEdit widgets to verify real Qt textChanged signal wiring
        win.callsign = QtWidgets.QLineEdit()
        win.other_2 = QtWidgets.QLineEdit()
        win.inputs_dict[win.callsign] = "callsign"
        win.inputs_dict[win.other_2] = "other_2"

        plugin.init_contest(win)
        assert win.other_2.styleSheet() == plugin.NORMAL_EXCH_STYLE

        # 1) 9A station (regular + 9A/ portable)
        win.callsign.setText("9A1A")
        assert win.other_2.styleSheet() == plugin.NORMAL_EXCH_STYLE  # empty exch -> normal

        win.other_2.setText("XX")  # invalid county -> red (preserves uppercase!)
        assert win.other_2.styleSheet() == plugin.INVALID_EXCH_STYLE
        assert "text-transform: uppercase;" in win.other_2.styleSheet()

        win.other_2.setText("28")  # numeric ITU for 9A -> red
        assert win.other_2.styleSheet() == plugin.INVALID_EXCH_STYLE

        win.other_2.setText("zg")  # valid county (case-insensitive) -> normal
        assert win.other_2.styleSheet() == plugin.NORMAL_EXCH_STYLE

        win.callsign.setText("9A/DL1ABC")
        win.other_2.setText("99")  # portable 9A with invalid county -> red
        assert win.other_2.styleSheet() == plugin.INVALID_EXCH_STYLE
        win.other_2.setText("ST")  # valid county -> normal
        assert win.other_2.styleSheet() == plugin.NORMAL_EXCH_STYLE

        # 2) Non-9A station
        win.callsign.setText("DL1ABC")
        # Previously "ST" was in other_2 -> callsign changed to non-9A -> immediately red!
        assert win.other_2.styleSheet() == plugin.INVALID_EXCH_STYLE

        for valid_itu in ("1", "06", "28", "44", "90"):
            win.other_2.setText(valid_itu)
            assert win.other_2.styleSheet() == plugin.NORMAL_EXCH_STYLE

        for invalid_itu in ("0", "91", "100", "ZG", "ABC"):
            win.other_2.setText(invalid_itu)
            assert win.other_2.styleSheet() == plugin.INVALID_EXCH_STYLE

        # 3) Linkage on callsign change & clearing
        win.other_2.setText("28")
        assert win.other_2.styleSheet() == plugin.NORMAL_EXCH_STYLE
        win.callsign.setText("9A1A")  # now "28" is invalid for 9A -> red
        assert win.other_2.styleSheet() == plugin.INVALID_EXCH_STYLE
        win.callsign.setText("")  # callsign cleared -> normal
        assert win.other_2.styleSheet() == plugin.NORMAL_EXCH_STYLE

        # Prefill linkage
        win.callsign.setText("DL1ABC")
        win.contact = {"CountryPrefix": "DL", "ZN": 28}
        win.other_2.setText("")
        plugin.prefill(win)
        assert win.other_2.text() == "28"
        assert win.other_2.styleSheet() == plugin.NORMAL_EXCH_STYLE

        # reset_label restores normal style even if currently red
        win.callsign.setText("9A1A")
        win.other_2.setText("ZZ")
        assert win.other_2.styleSheet() == plugin.INVALID_EXCH_STYLE
        plugin.reset_label(win)
        assert win.other_2.styleSheet() == plugin.NORMAL_EXCH_STYLE

        # 4) No duplicate signal connections on repeated init_contest
        plugin.init_contest(win)
        plugin.init_contest(win)
        call_count = 0
        orig_update = plugin.update_exchange_indicator

        def counting_update(ctx):
            nonlocal call_count
            call_count += 1
            return orig_update(ctx)

        with patch.object(plugin, "update_exchange_indicator", side_effect=counting_update):
            win.callsign.setText("9A1A")
            call_count = 0
            win.other_2.setText("BAD")
            assert call_count == 1, f"Expected 1 signal call, got {call_count}"

        # 5) Switching to another contest: signal guard prevents interfering
        other_contest = importlib.import_module("not1mm.plugins.general_contest")
        win.contest = other_contest
        win.other_2.setStyleSheet("text-transform: uppercase;")
        win.callsign.setText("9A1A")
        win.other_2.setText("INVALID_IN_9A")
        assert win.other_2.styleSheet() == "text-transform: uppercase;"

        # Switching back to 9A DX re-activates highlight cleanly
        win.contest = plugin
        plugin.init_contest(win)
        assert win.other_2.styleSheet() == plugin.INVALID_EXCH_STYLE

        # 6) Red highlight NEVER blocks logging via ESM (Run or S&P) or direct save
        win.pref["run_state"] = True
        win.callsign.setText("9A1A")
        win.other_2.setText("XX")  # red warning active
        assert win.other_2.styleSheet() == plugin.INVALID_EXCH_STYLE
        win.sent_keys.clear()
        win.messages.clear()
        plugin.process_esm(win, new_focused_widget=win.other_2, with_enter=True)
        assert win.sent_keys == ["QRZ"]
        assert plugin.show_qso(win) == 1
        assert win.messages == []  # no blocking popup

        win.pref["run_state"] = False
        win.callsign.setText("DL1ABC")
        win.other_2.setText("99")  # red warning active (invalid ITU)
        assert win.other_2.styleSheet() == plugin.INVALID_EXCH_STYLE
        win.sent_keys.clear()
        plugin.process_esm(win, new_focused_widget=win.other_2, with_enter=True)
        assert win.sent_keys == ["EXCH"]
        assert plugin.show_qso(win) == 2
        assert win.messages == []


if __name__ == "__main__":
    test_metadata_and_ui_loading()
    test_interface_and_prefill()
    test_scoring_non_9a_station()
    test_scoring_9a_station()
    test_night_bonus_boundaries()
    test_multipliers_and_exports_non_9a()
    test_multipliers_and_scoring_9a_station()
    test_esm()
    test_realtime_exchange_red_highlight_and_nonblocking()
    print("ALL 9A DX TESTS PASSED!")
