"""
9A DX Contest (Croatian DX Contest)
-----------------------------------
Website:        https://9adx-contest.com/
Mode:           CW, SSB
Bands:          160, 80, 40, 20, 15, 10m
Work stations:  Once per band per mode
Exchange:       9A stations:     RS(T) + 2-letter Croatian county code (34 counties)
                Non-9A stations: RS(T) + ITU Zone No.

QSO Points:
  Non-9A (International) stations:
    - Working 9A:              160/80/40m = 10 pts; 20/15/10m = 6 pts
    - Working different cont.: 160/80/40m =  6 pts; 20/15/10m = 3 pts
    - Working same cont. (incl. own country, non-9A):
                               160/80/40m =  2 pts; 20/15/10m = 1 pt
  9A (Croatian) stations:
    - Working 9A:              all bands  =  1 pt
    - Working EU (non-9A):     160/80m = 4 pts; 40/20/15/10m = 2 pts
    - Working non-EU (DX):     160/80m = 10 pts; 40m = 8 pts; 20/15/10m = 6 pts
  Night Bonus (all stations):
    - UTC 23:00 - 04:59: +2 bonus points per valid QSO

Multipliers (counted once per band per mode):
  Non-9A stations: each ITU Zone + each DXCC/WAE entity + each 9A county (34)
  9A stations:     each ITU Zone + each DXCC/WAE entity

Total Score:    Total QSO points x Total multipliers
Cabrillo name:  9A-DX
"""

# pylint: disable=invalid-name, unused-argument, unused-variable, c-extension-no-member, unused-import

import datetime
import logging
import sys
from pathlib import Path

from PyQt6 import QtWidgets

from not1mm.lib.ham_utility import get_logged_band
from not1mm.lib.plugin_common import gen_adif, get_points, imp_adif, online_score_xml
from not1mm.lib.version import __version__

logger = logging.getLogger(__name__)

assert imp_adif
assert online_score_xml

ALTEREGO = None

EXCHANGE_HINT = "ITU Zone or 9A County"

name = "9A DX"
cabrillo_name = "9A-DX"
mode = "BOTH"  # CW SSB BOTH RTTY

columns = [
    "YYYY-MM-DD HH:MM:SS",
    "Call",
    "Freq",
    "Mode",
    "Snt",
    "Rcv",
    "SentNr",
    "RcvNr",
    "M1",
    "M2",
    "PTS",
]

advance_on_space = [True, True, True, True, True]

# 1 once per contest, 2 work each band, 3 each band/mode, 4 no dupe checking
dupe_type = 3

CONTEST_BANDS = frozenset({1.8, 3.5, 7.0, 14.0, 21.0, 28.0})
LOW_BANDS_NON_9A = frozenset({1.8, 3.5, 7.0})
HIGH_BANDS_NON_9A = frozenset({14.0, 21.0, 28.0})
LOW_BANDS_9A = frozenset({1.8, 3.5})
HIGH_BANDS_9A = frozenset({14.0, 21.0, 28.0})

NORMAL_EXCH_STYLE = "text-transform: uppercase;"
INVALID_EXCH_STYLE = (
    "text-transform: uppercase; "
    "background-color: #7f1d1d; "
    "color: #ffffff; "
    "border: 1px solid #ef4444;"
)

COUNTIES_9A = frozenset(
    {
        "BJ",
        "BM",
        "CK",
        "DA",
        "DE",
        "DJ",
        "DU",
        "GS",
        "IM",
        "KA",
        "KC",
        "KR",
        "KT",
        "KZ",
        "MA",
        "NA",
        "NG",
        "OG",
        "OS",
        "PU",
        "PZ",
        "RI",
        "SB",
        "SI",
        "SK",
        "SL",
        "ST",
        "VK",
        "VT",
        "VU",
        "VZ",
        "ZD",
        "ZG",
        "ZU",
    }
)


def normalize_mode(raw_mode: str) -> str:
    """Normalize radio mode into contest mode group ('CW' or 'PH')."""
    upper = str(raw_mode or "").strip().upper()
    if upper in ("CW", "CW-U", "CW-L", "CWR", "CW-R"):
        return "CW"
    if upper in ("LSB", "USB", "SSB", "PH", "FM", "AM"):
        return "PH"
    return upper


def normalize_band(band, freq_khz=None) -> float:
    """Return canonical band_mhz float, falling back to freq_khz if Band is empty/0."""
    try:
        val = float(band)
        if val > 0:
            return val
    except (TypeError, ValueError):
        pass
    if freq_khz:
        try:
            freq_hz = str(int(round(float(freq_khz) * 1000)))
            return float(get_logged_band(freq_hz))
        except (TypeError, ValueError):
            pass
    return 0.0


def is_croatian_prefix(primary_pfx: str, entity: str = "") -> bool:
    """Return True if the CTY lookup corresponds to Croatia (9A)."""
    return (
        str(primary_pfx or "").strip().upper() == "9A"
        or str(entity or "").strip().lower() == "croatia"
    )


def parse_itu_zone(exchange: str) -> int | None:
    """Parse a valid numeric ITU zone (1..90) from an exchange string."""
    text = str(exchange or "").strip()
    if text.isdigit():
        zone = int(text)
        if 1 <= zone <= 90:
            return zone
    return None


def parse_9a_county(exchange: str) -> str | None:
    """Parse a valid 2-letter 9A county abbreviation from an exchange string."""
    text = str(exchange or "").strip().upper()
    if text in COUNTIES_9A:
        return text
    return None


def is_night_bonus(timestamp: str) -> bool:
    """Return True if timestamp falls in UTC 23:00 - 04:59 (inclusive)."""
    if not timestamp:
        return False
    ts = str(timestamp).strip()
    try:
        # Standard format: 'YYYY-MM-DD HH:MM:SS' or ISO 'YYYY-MM-DDTHH:MM:SS'
        dt = datetime.datetime.fromisoformat(ts[:19])
        return dt.hour == 23 or dt.hour < 5
    except ValueError:
        return False


def _lookup_cty(self, call: str) -> tuple[str, str, str, int]:
    """Return (primary_pfx, entity, continent, itu_zone) for a callsign."""
    if not call:
        return ("", "", "", 0)
    result = self.cty_lookup(call)
    if result is not None:
        try:
            item = result.get(next(iter(result)))
            if isinstance(item, dict):
                return (
                    str(item.get("primary_pfx", "") or ""),
                    str(item.get("entity", "") or ""),
                    str(item.get("continent", "") or ""),
                    int(item.get("itu", 0) or 0),
                )
        except (StopIteration, AttributeError, ValueError, TypeError):
            pass
    return ("", "", "", 0)


def calculate_qso_points(
    my_is_9a: bool,
    my_continent: str,
    his_is_9a: bool,
    his_continent: str,
    band: float,
    timestamp: str,
    is_dupe: bool = False,
) -> int:
    """Compute QSO points (including UTC 23:00-04:59 +2 night bonus)."""
    if is_dupe or band not in CONTEST_BANDS or not his_continent:
        return 0

    if my_is_9a:
        if his_is_9a:
            base = 1
        elif his_continent == "EU":
            base = 4 if band in LOW_BANDS_9A else 2
        else:
            if band in LOW_BANDS_9A:
                base = 10
            elif band == 7.0:
                base = 8
            else:
                base = 6
    else:
        is_low = band in LOW_BANDS_NON_9A
        if his_is_9a:
            base = 10 if is_low else 6
        elif my_continent and his_continent != my_continent:
            base = 6 if is_low else 3
        else:
            base = 2 if is_low else 1

    if is_night_bonus(timestamp):
        return base + 2
    return base


def _station_is_9a(self) -> bool:
    """Return True if our own station is in Croatia (9A)."""
    my_pfx, my_entity, _, _ = _lookup_cty(self, self.station.get("Call", ""))
    return is_croatian_prefix(my_pfx, my_entity)


def _contact_mult_keys(
    self, contact: dict, my_is_9a: bool
) -> tuple[tuple | None, tuple | None, str]:
    """Return (m1_key, m2_key, m1_kind) for a contact.

    m1_kind is one of 'county', 'itu', or ''.
    m1_key is per (band, mode_group, county_or_itu).
    m2_key is per (band, mode_group, dxcc_wae_pfx).
    """
    band = normalize_band(contact.get("Band", 0), contact.get("Freq", 0))
    if band not in CONTEST_BANDS:
        return (None, None, "")

    mode_group = normalize_mode(contact.get("Mode", ""))
    if not mode_group:
        return (None, None, "")

    call = str(contact.get("Call", "") or "").upper()
    pfx = str(contact.get("CountryPrefix", "") or "").strip()
    entity = ""
    if not pfx and call:
        pfx, entity, _, _ = _lookup_cty(self, call)
    pfx_upper = pfx.upper()
    his_is_9a = is_croatian_prefix(pfx_upper, entity)

    nr = str(contact.get("NR", "") or "").strip().upper()
    m1_key = None
    m1_kind = ""

    if his_is_9a:
        county = parse_9a_county(nr)
        if county and not my_is_9a:
            m1_key = (band, mode_group, "COUNTY", county)
            m1_kind = "county"
    else:
        itu = parse_itu_zone(nr)
        if itu is not None:
            m1_key = (band, mode_group, "ITU", itu)
            m1_kind = "itu"

    m2_key = None
    if pfx_upper and "/MM" not in call:
        m2_key = (band, mode_group, pfx_upper)

    return (m1_key, m2_key, m1_kind)


def is_exchange_valid(self, call: str, exchange: str) -> bool:
    """Return True if the exchange is valid (or empty/callsign empty/unresolved).

    Only used for visual hint styling; never blocks logging a QSO.
    """
    call_str = str(call or "").strip().upper()
    exch_str = str(exchange or "").strip().upper()
    if not call_str or not exch_str:
        return True

    pfx, entity, _, _ = _lookup_cty(self, call_str)
    if not pfx and not entity:
        return True

    if is_croatian_prefix(pfx, entity):
        return parse_9a_county(exch_str) is not None
    return parse_itu_zone(exch_str) is not None


def update_exchange_indicator(self) -> bool:
    """Apply red warning style to other_2 when exchange is invalid; restore normal style otherwise.

    Returns True if valid (normal style applied), False if invalid (red warning applied).
    """
    valid = is_exchange_valid(self, self.callsign.text(), self.other_2.text())
    if hasattr(self.other_2, "setStyleSheet"):
        self.other_2.setStyleSheet(NORMAL_EXCH_STYLE if valid else INVALID_EXCH_STYLE)
    return valid


def _connect_validation_signals(self) -> None:
    """Connect Qt textChanged signals once per MainWindow instance with active-contest guard."""
    if getattr(self, "_9a_dx_signals_connected", False):
        return

    this_module = sys.modules[__name__]

    def _on_input_changed(*_args):
        if getattr(self, "contest", None) is not this_module:
            return
        update_exchange_indicator(self)

    connected = False
    for widget in (getattr(self, "other_2", None), getattr(self, "callsign", None)):
        signal = getattr(widget, "textChanged", None)
        if signal is not None and hasattr(signal, "connect"):
            signal.connect(_on_input_changed)
            connected = True

    if connected:
        self._9a_dx_signals_connected = True
        self._9a_dx_on_input_changed = _on_input_changed


def init_contest(self):
    """setup plugin"""
    set_tab_next(self)
    set_tab_prev(self)
    interface(self)
    self.next_field = self.other_2
    _connect_validation_signals(self)
    update_exchange_indicator(self)


def interface(self):
    """Setup user interface"""
    self.field1.show()
    self.field2.show()
    self.field3.hide()
    self.field4.show()
    self.snt_label.setText("SNT")
    self.field1.setAccessibleName("RST Sent")
    self.exch_label.setText(
        QtWidgets.QApplication.translate("ContestPlugin", "County/ITU")
    )
    self.field4.setAccessibleName("County or I T U Zone")
    if hasattr(self.other_2, "setStyleSheet"):
        self.other_2.setStyleSheet(NORMAL_EXCH_STYLE)


def reset_label(self):
    """reset label after field cleared"""
    if hasattr(self.other_2, "setStyleSheet"):
        self.other_2.setStyleSheet(NORMAL_EXCH_STYLE)


def set_tab_next(self):
    """Set TAB Advances"""
    self.tab_next = {
        self.callsign: self.sent,
        self.sent: self.receive,
        self.receive: self.other_2,
        self.other_1: self.callsign,
        self.other_2: self.callsign,
    }


def set_tab_prev(self):
    """Set TAB Advances"""
    self.tab_prev = {
        self.callsign: self.other_2,
        self.sent: self.callsign,
        self.receive: self.sent,
        self.other_1: self.receive,
        self.other_2: self.receive,
    }


def set_contact_vars(self):
    """Contest Specific"""
    self.contact["SNT"] = self.sent.text()
    self.contact["RCV"] = self.receive.text()
    sent_exch = (
        self.other_1.text().strip().upper()
        or str(self.contest_settings.get("SentExchange", "") or "").strip().upper()
    )
    self.contact["SentNr"] = sent_exch
    rcv_exch = self.other_2.text().strip().upper()
    self.contact["NR"] = rcv_exch
    itu_val = parse_itu_zone(rcv_exch)
    if itu_val is not None:
        self.contact["ZN"] = itu_val

    self.contact["IsMultiplier1"] = 0
    self.contact["IsMultiplier2"] = 0

    if self.contact_is_dupe > 0:
        return

    my_is_9a = _station_is_9a(self)
    m1_key, m2_key, _ = _contact_mult_keys(self, self.contact, my_is_9a)
    if m1_key is None and m2_key is None:
        return

    existing = self.database.fetch_all_contacts_asc() or []
    seen_m1 = set()
    seen_m2 = set()
    for row in existing:
        row_m1, row_m2, _ = _contact_mult_keys(self, row, my_is_9a)
        if row_m1 is not None:
            seen_m1.add(row_m1)
        if row_m2 is not None:
            seen_m2.add(row_m2)

    if m1_key is not None and m1_key not in seen_m1:
        self.contact["IsMultiplier1"] = 1
    if m2_key is not None and m2_key not in seen_m2:
        self.contact["IsMultiplier2"] = 1


def predupe(self):
    """called after callsign entered"""
    update_exchange_indicator(self)


def prefill(self):
    """Populate SentNr from SentExchange and auto-prefill ITU Zone for non-9A calls."""
    self.other_1.setText(
        str(self.contest_settings.get("SentExchange", "") or "").strip().upper()
    )
    if len(self.other_2.text()) == 0:
        call = self.callsign.text().strip().upper()
        pfx = str(self.contact.get("CountryPrefix", "") or "").strip()
        entity = ""
        itu = 0
        if call:
            looked_pfx, entity, _, itu = _lookup_cty(self, call)
            if not pfx:
                pfx = looked_pfx
        if not is_croatian_prefix(pfx, entity):
            zone = self.contact.get("ZN", 0) or itu
            if zone:
                self.other_2.setText(str(zone))
    update_exchange_indicator(self)


def points(self):
    """Calculate QSO points for current contact."""
    if self.contact_is_dupe > 0:
        return 0

    my_pfx, my_entity, my_continent, _ = _lookup_cty(
        self, self.station.get("Call", "")
    )
    my_is_9a = is_croatian_prefix(my_pfx, my_entity)

    his_call = self.contact.get("Call", "")
    his_pfx, his_entity, his_continent, _ = _lookup_cty(self, his_call)
    if not his_pfx:
        his_pfx = str(self.contact.get("CountryPrefix", "") or "")
    if not his_continent:
        his_continent = str(self.contact.get("Continent", "") or "")
    his_is_9a = is_croatian_prefix(his_pfx, his_entity)

    band = normalize_band(self.contact.get("Band", 0), self.contact.get("Freq", 0))
    ts = self.contact.get("TS", "")
    return calculate_qso_points(
        my_is_9a=my_is_9a,
        my_continent=my_continent,
        his_is_9a=his_is_9a,
        his_continent=his_continent,
        band=band,
        timestamp=ts,
        is_dupe=False,
    )


def show_mults(self, rtc=None):
    """Return total multiplier count across ITU zones, DXCC/WAE entities, and 9A counties."""
    my_is_9a = _station_is_9a(self)
    all_contacts = self.database.fetch_all_contacts_asc() or []

    dxcc_mults = set()
    itu_mults = set()
    county_mults = set()
    seen_qsos = set()

    for row in all_contacts:
        call = str(row.get("Call", "") or "").strip().upper()
        band = normalize_band(row.get("Band", 0), row.get("Freq", 0))
        mode_group = normalize_mode(row.get("Mode", ""))
        if not call or band not in CONTEST_BANDS or not mode_group:
            continue
        qso_key = (call, band, mode_group)
        if qso_key in seen_qsos:
            continue
        seen_qsos.add(qso_key)

        m1_key, m2_key, m1_kind = _contact_mult_keys(self, row, my_is_9a)
        if m1_key is not None:
            if m1_kind == "county":
                county_mults.add(m1_key)
            elif m1_kind == "itu":
                itu_mults.add(m1_key)
        if m2_key is not None:
            dxcc_mults.add(m2_key)

    if rtc is not None:
        return (len(dxcc_mults), len(itu_mults), len(county_mults))
    return len(dxcc_mults) + len(itu_mults) + len(county_mults)


def show_qso(self):
    """Return qso count"""
    result = self.database.fetch_qso_count()
    if result:
        return int(result.get("qsos", 0))
    return 0


def calc_score(self):
    """Return calculated score"""
    result = self.database.fetch_points()
    if result is not None:
        score = result.get("Points", "0")
        if score is None:
            score = "0"
        contest_points = int(score)
        mults = show_mults(self)
        return contest_points * mults
    return 0


def adif(self):
    """Call the generate ADIF function"""
    gen_adif(self, cabrillo_name, "9A-DX")


def output_cabrillo_line(line_to_output, ending, file_descriptor, file_encoding):
    """"""
    print(
        line_to_output.encode(file_encoding, errors="ignore").decode(),
        end=ending,
        file=file_descriptor,
    )


def cabrillo(self, file_encoding):
    """Generates Cabrillo 3.0 file for 9A DX Contest."""
    logger.debug("******Cabrillo*****")
    logger.debug("Station: %s", f"{self.station}")
    logger.debug("Contest: %s", f"{self.contest_settings}")
    now = datetime.datetime.now()
    date_time = now.strftime("%Y-%m-%d_%H-%M-%S")
    filename = (
        str(Path.home())
        + "/"
        + f"{self.station.get('Call', '').upper().replace('/', '-')}_{cabrillo_name}_{date_time}.log"
    )
    logger.debug("%s", filename)
    log = self.database.fetch_all_contacts_asc()
    try:
        with open(filename, "w", encoding=file_encoding, newline="") as file_descriptor:
            output_cabrillo_line(
                "START-OF-LOG: 3.0",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            output_cabrillo_line(
                f"CREATED-BY: Not1MM v{__version__}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            output_cabrillo_line(
                f"CONTEST: {cabrillo_name}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            if self.station.get("Club", ""):
                output_cabrillo_line(
                    f"CLUB: {self.station.get('Club', '').upper()}",
                    "\r\n",
                    file_descriptor,
                    file_encoding,
                )
            output_cabrillo_line(
                f"CALLSIGN: {self.station.get('Call', '')}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            output_cabrillo_line(
                f"LOCATION: {self.station.get('ARRLSection', '')}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            output_cabrillo_line(
                f"CATEGORY-OPERATOR: {self.contest_settings.get('OperatorCategory', '')}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            output_cabrillo_line(
                f"CATEGORY-ASSISTED: {self.contest_settings.get('AssistedCategory', '')}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            output_cabrillo_line(
                f"CATEGORY-BAND: {self.contest_settings.get('BandCategory', '')}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            cat_mode = self.contest_settings.get("ModeCategory", "")
            if cat_mode in ["SSB+CW", "SSB+CW+DIGITAL"]:
                cat_mode = "MIXED"
            output_cabrillo_line(
                f"CATEGORY-MODE: {cat_mode}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            output_cabrillo_line(
                f"CATEGORY-TRANSMITTER: {self.contest_settings.get('TransmitterCategory', '')}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            if self.contest_settings.get("OverlayCategory", "") != "N/A":
                output_cabrillo_line(
                    f"CATEGORY-OVERLAY: {self.contest_settings.get('OverlayCategory', '')}",
                    "\r\n",
                    file_descriptor,
                    file_encoding,
                )
            output_cabrillo_line(
                f"GRID-LOCATOR: {self.station.get('GridSquare', '')}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            output_cabrillo_line(
                f"CATEGORY-POWER: {self.contest_settings.get('PowerCategory', '')}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            output_cabrillo_line(
                f"CLAIMED-SCORE: {calc_score(self)}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            ops = ""
            list_of_ops = self.database.get_ops()
            for op in list_of_ops:
                ops += f"{op.get('Operator', '')}, "
            if self.station.get("Call", "") not in ops:
                ops += f"@{self.station.get('Call', '')}"
            else:
                ops = ops.rstrip(", ")
            output_cabrillo_line(
                f"OPERATORS: {ops}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            output_cabrillo_line(
                f"NAME: {self.station.get('Name', '')}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            output_cabrillo_line(
                f"ADDRESS: {self.station.get('Street1', '')}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            output_cabrillo_line(
                f"ADDRESS-CITY: {self.station.get('City', '')}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            output_cabrillo_line(
                f"ADDRESS-STATE-PROVINCE: {self.station.get('State', '')}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            output_cabrillo_line(
                f"ADDRESS-POSTALCODE: {self.station.get('Zip', '')}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            output_cabrillo_line(
                f"ADDRESS-COUNTRY: {self.station.get('Country', '')}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            output_cabrillo_line(
                f"EMAIL: {self.station.get('Email', '')}",
                "\r\n",
                file_descriptor,
                file_encoding,
            )
            for contact in log:
                the_date_and_time = contact.get("TS", "")
                themode = normalize_mode(contact.get("Mode", ""))
                frequency = str(round(contact.get("Freq", 0))).rjust(5)

                loggeddate = the_date_and_time[:10]
                loggedtime = the_date_and_time[11:13] + the_date_and_time[14:16]
                sent_nr = (
                    "" if contact.get("SentNr") is None else str(contact.get("SentNr"))
                )
                rcv_nr = "" if contact.get("NR") is None else str(contact.get("NR"))
                output_cabrillo_line(
                    f"QSO: {frequency} {themode} {loggeddate} {loggedtime} "
                    f"{contact.get('StationPrefix', '').ljust(13)} "
                    f"{str(contact.get('SNT', '')).ljust(3)} "
                    f"{sent_nr.ljust(6)} "
                    f"{contact.get('Call', '').ljust(13)} "
                    f"{str(contact.get('RCV', '')).ljust(3)} "
                    f"{rcv_nr.ljust(6)}",
                    "\r\n",
                    file_descriptor,
                    file_encoding,
                )
            output_cabrillo_line("END-OF-LOG:", "\r\n", file_descriptor, file_encoding)
        self.show_message_box(f"Cabrillo saved to: {filename}")
    except OSError as exception:
        logger.critical("cabrillo: IO error: %s, writing to %s", exception, filename)
        self.show_message_box(f"Error saving Cabrillo: {exception} {filename}")
        return


def recalculate_mults(self):
    """Recalculates points and multipliers after change or import of logged QSOs."""
    my_pfx, my_entity, my_continent, _ = _lookup_cty(
        self, self.station.get("Call", "")
    )
    my_is_9a = is_croatian_prefix(my_pfx, my_entity)

    all_contacts = self.database.fetch_all_contacts_asc() or []
    seen_qsos = set()
    seen_m1 = set()
    seen_m2 = set()

    for contact in all_contacts:
        contact["IsMultiplier1"] = 0
        contact["IsMultiplier2"] = 0

        call = str(contact.get("Call", "") or "").strip().upper()
        band = normalize_band(contact.get("Band", 0), contact.get("Freq", 0))
        mode_group = normalize_mode(contact.get("Mode", ""))
        qso_key = (call, band, mode_group)
        is_dupe = qso_key in seen_qsos
        if not is_dupe and call and band in CONTEST_BANDS and mode_group:
            seen_qsos.add(qso_key)

        his_pfx, his_entity, his_continent, _ = _lookup_cty(self, call)
        if not his_pfx:
            his_pfx = str(contact.get("CountryPrefix", "") or "")
        if not his_continent:
            his_continent = str(contact.get("Continent", "") or "")
        his_is_9a = is_croatian_prefix(his_pfx, his_entity)

        contact["Points"] = calculate_qso_points(
            my_is_9a=my_is_9a,
            my_continent=my_continent,
            his_is_9a=his_is_9a,
            his_continent=his_continent,
            band=band,
            timestamp=contact.get("TS", ""),
            is_dupe=is_dupe,
        )

        if not is_dupe:
            m1_key, m2_key, _ = _contact_mult_keys(self, contact, my_is_9a)
            if m1_key is not None and m1_key not in seen_m1:
                seen_m1.add(m1_key)
                contact["IsMultiplier1"] = 1
            if m2_key is not None and m2_key not in seen_m2:
                seen_m2.add(m2_key)
                contact["IsMultiplier2"] = 1

        self.database.change_contact(contact)

    cmd = {"cmd": "UPDATELOG"}
    if getattr(self, "log_window", None):
        self.log_window.msg_from_main(cmd)


def process_esm(self, new_focused_widget=None, with_enter=False):
    """ESM State Machine"""
    if new_focused_widget is not None:
        self.current_widget = self.inputs_dict.get(new_focused_widget)

    for a_button in [
        self.esm_dict["CQ"],
        self.esm_dict["EXCH"],
        self.esm_dict["QRZ"],
        self.esm_dict["AGN"],
        self.esm_dict["HISCALL"],
        self.esm_dict["MYCALL"],
        self.esm_dict["QSOB4"],
    ]:
        if a_button is not None:
            self.restore_button_color(a_button)

    buttons_to_send = []

    if self.pref.get("run_state"):
        if self.current_widget == "callsign":
            if len(self.callsign.text()) < 3:
                self.make_button_green(self.esm_dict["CQ"])
                buttons_to_send.append(self.esm_dict["CQ"])
            elif len(self.callsign.text()) > 2:
                self.make_button_green(self.esm_dict["HISCALL"])
                self.make_button_green(self.esm_dict["EXCH"])
                buttons_to_send.append(self.esm_dict["HISCALL"])
                buttons_to_send.append(self.esm_dict["EXCH"])

        elif self.current_widget == "other_2":
            if self.other_2.text().strip() == "":
                self.make_button_green(self.esm_dict["AGN"])
                buttons_to_send.append(self.esm_dict["AGN"])
            else:
                self.make_button_green(self.esm_dict["QRZ"])
                buttons_to_send.append(self.esm_dict["QRZ"])
                buttons_to_send.append("LOGIT")

        if with_enter is True and bool(len(buttons_to_send)):
            for button in buttons_to_send:
                if button:
                    if button == "LOGIT":
                        self.save_contact()
                        continue
                    self.process_function_key(button)
    else:
        if self.current_widget == "callsign":
            if len(self.callsign.text()) > 2:
                self.make_button_green(self.esm_dict["MYCALL"])
                buttons_to_send.append(self.esm_dict["MYCALL"])

        elif self.current_widget == "other_2":
            if self.other_2.text().strip() == "":
                self.make_button_green(self.esm_dict["AGN"])
                buttons_to_send.append(self.esm_dict["AGN"])
            else:
                self.make_button_green(self.esm_dict["EXCH"])
                buttons_to_send.append(self.esm_dict["EXCH"])
                buttons_to_send.append("LOGIT")

        if with_enter is True and bool(len(buttons_to_send)):
            for button in buttons_to_send:
                if button:
                    if button == "LOGIT":
                        self.save_contact()
                        continue
                    self.process_function_key(button)


def populate_history_info_line(self):
    result = self.database.fetch_call_history(self.callsign.text())
    if result:
        exch = (
            result.get("Exch1")
            or result.get("Sect")
            or (str(result.get("ITUZone")) if result.get("ITUZone") else "")
        )
        parts = [
            p
            for p in (
                result.get("Call", ""),
                exch,
                result.get("UserText", ""),
            )
            if p
        ]
        self.history_info.setText(", ".join(parts))
    else:
        self.history_info.setText("")


def check_call_history(self):
    """"""
    result = self.database.fetch_call_history(self.callsign.text())
    if result:
        self.history_info.setText(f"{result.get('UserText', '')}")
        if self.other_2.text() == "":
            exch = (
                result.get("Exch1")
                or result.get("Sect")
                or (str(result.get("ITUZone")) if result.get("ITUZone") else "")
            )
            if exch:
                self.other_2.setText(f"{exch}")
    update_exchange_indicator(self)


def get_mults(self):
    """Get mults for RTC XML"""
    dxcc_count, itu_count, county_count = show_mults(self, rtc=True)
    mults = {
        "country": dxcc_count,
        "zone": itu_count,
    }
    if county_count:
        mults["state"] = county_count
    return mults


def just_points(self):
    """Get points for RTC XML"""
    return get_points(self)


def set_self(the_outie):
    """Store reference to main window for UDP ADIF handler."""
    globals()["ALTEREGO"] = the_outie


def ft8_handler(the_packet: dict):
    """Process WSJT-X / fldigi UDP ADIF QSO packets."""
    if ALTEREGO is not None:
        ALTEREGO.callsign.setText(the_packet.get("CALL", ""))
        ALTEREGO.contact["Call"] = the_packet.get("CALL", "")
        ALTEREGO.sent.setText(the_packet.get("RST_SENT", "599"))
        ALTEREGO.receive.setText(the_packet.get("RST_RCVD", "599"))
        ALTEREGO.contact["SNT"] = the_packet.get("RST_SENT", "599")
        ALTEREGO.contact["RCV"] = the_packet.get("RST_RCVD", "599")
        rcv_exch = the_packet.get("SRX_STRING") or the_packet.get("SRX") or ""
        ALTEREGO.other_2.setText(str(rcv_exch))
        if the_packet.get("SUBMODE"):
            ALTEREGO.contact["Mode"] = the_packet.get("SUBMODE", "ERR")
        else:
            ALTEREGO.contact["Mode"] = the_packet.get("MODE", "ERR")
        ALTEREGO.contact["Freq"] = round(
            float(the_packet.get("FREQ", "0.0")) * 1000, 2
        )
        ALTEREGO.contact["QSXFreq"] = round(
            float(the_packet.get("FREQ", "0.0")) * 1000, 2
        )
        ALTEREGO.contact["Band"] = get_logged_band(
            str(int(float(the_packet.get("FREQ", "0.0")) * 1000000))
        )
        ALTEREGO.save_contact()
