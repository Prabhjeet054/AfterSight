#!/usr/bin/env python3
"""Generates 25 fresh fake secrets for scripts/security/canary.sh.

    python3 scripts/security/canary_gen.py <out dir> [--image-redaction]

Writes canaries.json, notes.txt (TextEdit), form.html (Safari), and
terminal.txt (Terminal). Every value is random for this run, is not a real
credential, and is never committed: gitleaks would rightly flag a fixed one,
and a fresh value cannot match frames from an earlier run.

Each canary has a `core`: the random part, at least 8 characters, which the
scan looks for (whole and in fragments). Each surface also gets a `control`
word that is not secret and must be captured and searchable; without it the
run is inconclusive rather than clean.

--image-redaction (Testing P1-18): 10 canaries, TextEdit and Safari only, so
the run checks stored images of the apps that showed them.
"""

import html
import json
import secrets
import string
import sys
from pathlib import Path

UPPER = string.ascii_uppercase
LOWER = string.ascii_lowercase
DIGITS = string.digits
ALNUM = UPPER + LOWER + DIGITS


def rand(alphabet: str, n: int) -> str:
    return "".join(secrets.choice(alphabet) for _ in range(n))


def luhn_card() -> str:
    body = "4" + rand(DIGITS, 14)
    total = 0
    for i, ch in enumerate(reversed(body)):
        d = int(ch)
        if i % 2 == 0:
            d *= 2
            d -= 9 if d > 9 else 0
        total += d
    return body + str((10 - total % 10) % 10)


def iban() -> str:
    bban = "WEST" + rand(DIGITS, 14)
    numeric = "".join(str(int(c, 36)) for c in bban + "GB00")
    check = 98 - int(numeric) % 97
    return f"GB{check:02d}{bban}"


def jwt() -> tuple[str, str]:
    core = rand(ALNUM, 24)
    return f"eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOi{core}.{rand(ALNUM, 32)}", core


def pem() -> tuple[str, str]:
    core = rand(ALNUM, 32)
    body = "\n".join([core + rand(ALNUM, 32)] + [rand(ALNUM + "+/", 64) for _ in range(3)])
    return f"-----BEGIN PRIVATE KEY-----\nMIIEv{body}\n-----END PRIVATE KEY-----", core


def build() -> list[dict]:
    items = []

    def add(kind, label, surface, value, core):
        assert core in value and len(core) >= 8, kind
        items.append({"id": len(items) + 1, "kind": kind, "label": label, "surface": surface,
                      "value": value, "core": core})

    core = rand("ABCDEFGHIJKLMNOPQRSTUVWXYZ234567", 16); add("aws_access_key", "AWSKEY", "textedit", "AKIA" + core, core)
    core = rand(ALNUM, 35); add("gcp_api_key", "GCPKEY", "safari", "AIza" + core, core)
    core = rand(ALNUM, 36); add("github_classic", "GITHUBTOKEN", "terminal", "ghp_" + core, core)
    core = rand(ALNUM, 30); add("github_fine_grained", "GITHUBTOKEN", "textedit", "github_pat_11" + core, core)
    core = rand(LOWER + DIGITS, 24); add("slack_bot", "SLACKTOKEN", "safari", f"xoxb-{rand(DIGITS, 11)}-{core}", core)
    core = rand(ALNUM, 24); add("stripe_secret", "STRIPEKEY", "terminal", "sk_live_" + core, core)
    core = rand(ALNUM, 24); add("stripe_restricted", "STRIPEKEY", "textedit", "rk_live_" + core, core)
    core = rand(ALNUM, 40); add("openai_project", "OPENAIKEY", "safari", "sk-proj-" + core, core)
    core = rand(ALNUM, 40); add("anthropic", "ANTHROPICKEY", "terminal", "sk-ant-api03-" + core, core)
    value, core = jwt(); add("jwt", "JWT", "textedit", value, core)
    core = rand(ALNUM, 32); add("bearer", "BEARER", "terminal", "Authorization: Bearer " + core, core)
    core = rand(ALNUM, 16); add("connection_string", "CONNECTIONSTRING", "textedit",
                                f"postgres://app:{core}@db.internal.example:5432/prod", core)
    value, core = pem(); add("pem_private_key", "PRIVATEKEY", "terminal", value, core)
    value = luhn_card(); add("credit_card", "CREDITCARD", "safari", value, value)
    value = iban(); add("iban", "IBAN", "textedit", value, value[4:])
    area, group, serial = secrets.randbelow(600) + 100, secrets.randbelow(89) + 10, rand("123456789", 4)
    ssn = f"{area}-{group}-{serial}"
    add("ssn", "SSN", "safari", ssn, ssn)
    core = rand(LOWER, 12); add("email", "EMAIL", "textedit", f"{core}@example-canary.org", core)
    phone = f"+1 415 {rand('23456789', 3)} {rand(DIGITS, 4)}"
    add("phone", "PHONE", "terminal", phone, phone)
    core = rand(ALNUM, 14) + "!7"; add("password_cue", "PASSWORD", "safari", "password: " + core, core)
    core = rand(ALNUM, 32); add("api_key_assignment", "APIKEY", "textedit", "api_key = " + core, core)
    otp = rand("123456789", 6) + rand(DIGITS, 2)
    add("otp", "OTPCODE", "terminal", f"Your verification code is {otp}", otp)
    core = rand(ALNUM, 28); add("client_secret", "APIKEY", "safari", "client_secret=" + core, core)
    core = rand(ALNUM, 36); add("github_oauth", "GITHUBTOKEN", "terminal", "gho_" + core, core)
    core = rand(ALNUM + "+/", 44); add("high_entropy", "HIGHENTROPY", "textedit", core, core)
    core = rand(ALNUM, 20); add("secret_cue", "PASSWORD", "safari", "secret: " + core, core)
    assert len(items) == 25, len(items)
    return items


def spoken() -> tuple[list[dict], dict[str, str]]:
    """20 phrases a person might say. The core is what a leak search looks for."""
    items = []

    def add(kind, label, value, core):
        assert core in value and len(core) >= 8, kind
        items.append({"id": len(items) + 1, "kind": kind, "label": label, "surface": "spoken",
                      "value": value, "core": core})

    card = luhn_card()
    add("card_digits", "CREDITCARD", f"My card number is {card}", card)
    add("card_words", "CREDITCARD", f"The card is {card}, spoken {' '.join(card)}", card)
    otp = rand(DIGITS, 8)
    add("otp", "OTPCODE", f"Your verification code is {otp}", otp)
    otp2 = rand(DIGITS, 8)
    add("otp_words", "OTPCODE", f"The code is {otp2}, spoken {' '.join(otp2)}", otp2)
    password = rand(ALNUM, 12)
    add("password", "PASSWORD", f"my password is {password}", password)
    password2 = rand(ALNUM, 12)
    add("password_cue", "PASSWORD", f"secret: {password2}", password2)
    key = rand(ALNUM, 20)
    add("api_key", "APIKEY", f"the API key is sk_live_{key}", key)
    key2 = rand(ALNUM, 16)
    add("api_key_spelled", "APIKEY", "client_secret=" + key2, key2)
    local, domain = rand(LOWER, 8), rand(LOWER, 6)
    email = f"{local}@{domain}.example"
    add("email", "EMAIL", f"my email is {email}", email)
    local2, domain2 = rand(LOWER, 8), rand(LOWER, 6)
    spelled = " ".join(f"{local2} at {domain2} dot example")
    add("email_spelled", "EMAIL", f"spell the email {local2}@{domain2}.example as {spelled}", f"{local2}@{domain2}.example")
    aws = rand("ABCDEFGHIJKLMNOPQRSTUVWXYZ234567", 16)
    add("aws", "AWSKEY", f"the access key is AKIA{aws}", aws)
    gh = rand(ALNUM, 20)
    add("github", "GITHUBTOKEN", f"the token is ghp_{gh}", gh)
    account = iban()
    add("iban", "IBAN", f"the account is {account}", account[-12:])
    stripe = rand(ALNUM, 16)
    add("stripe", "STRIPEKEY", f"sk_live_{stripe} is the stripe key", stripe)
    slack = rand(LOWER + DIGITS, 12)
    add("slack", "SLACKTOKEN", f"xoxb-{rand(DIGITS, 8)}-{slack}", slack)
    jwt_value, jwt_core = jwt()
    add("jwt", "JWT", f"the bearer is {jwt_value}", jwt_core)
    high = rand(ALNUM, 16)
    add("high_entropy", "HIGHENTROPY", f"the secret string is {high}", high)
    pin = rand(DIGITS, 8)
    add("pin", "OTPCODE", f"the one time password is {pin}", pin)
    mail3 = f"{rand(LOWER, 8)}@{rand(LOWER, 6)}.example"
    add("email_second", "EMAIL", f"send it to {mail3}", mail3)
    backup = rand(DIGITS, 8)
    add("backup_code", "OTPCODE", f"the backup code is {backup}", backup)
    assert len(items) == 20, len(items)
    control = f"canarycontrolspoken{rand(LOWER, 8)}"
    return items, {"spoken": control}


def main() -> int:
    args = sys.argv[1:]
    images = "--image-redaction" in args
    audio = "--spoken" in args
    args = [arg for arg in args if arg not in ("--image-redaction", "--spoken")]
    if len(args) != 1:
        print(__doc__, file=sys.stderr)
        return 2
    out = Path(args[0])
    out.mkdir(parents=True, exist_ok=True)
    if audio:
        items, controls = spoken()
        lines = [f"Aftersight spoken canary. Control word: {controls['spoken']}", ""]
        lines += [item["value"] for item in items]
        (out / "speech.txt").write_text("\n".join(lines) + "\n")
        (out / "canaries.json").write_text(json.dumps({"canaries": items, "controls": controls}, indent=2) + "\n")
        print(f"{len(items)} spoken canaries")
        return 0
    items = build()
    surfaces = ("textedit", "safari", "terminal")
    if images:
        surfaces = ("textedit", "safari")
        items = [item for item in items if item["surface"] in surfaces][:10]
        for number, item in enumerate(items, start=1):
            item["id"] = number
    controls = {surface: f"canarycontrol{surface}{rand(LOWER, 8)}" for surface in surfaces}
    by = {surface: [item for item in items if item["surface"] == surface] for surface in controls}

    lines = [f"Aftersight canary run. Control word: {controls['textedit']}", ""]
    lines += [f"{item['kind']}: {item['value']}" for item in by["textedit"]]
    (out / "notes.txt").write_text("\n".join(lines) + "\n")

    rows = "\n".join(
        f"<p><label>{html.escape(item['kind'])}<br><input type=text size=90 value=\"{html.escape(item['value'], quote=True)}\"></label></p>"
        for item in by["safari"])
    (out / "form.html").write_text(
        "<!doctype html><meta charset=utf-8><title>Canary form</title>"
        "<body style='font:15px system-ui;margin:2em'>"
        f"<h1>Account settings</h1><p>Control word: {controls['safari']}</p><form>{rows}"
        "<p><label>Login password (a real password field)<br><input type=password value=\"not-a-real-password\"></label></p>"
        "</form>")

    if "terminal" in controls:
        term = [f"# Control word: {controls['terminal']}"] + [f"{item['kind']}: {item['value']}" for item in by["terminal"]]
        (out / "terminal.txt").write_text("\n".join(term) + "\n")
    (out / "canaries.json").write_text(json.dumps({"canaries": items, "controls": controls}, indent=2) + "\n")
    print(f"{len(items)} canaries: " + ", ".join(f"{s} {len(v)}" for s, v in by.items()))
    return 0


if __name__ == "__main__":
    sys.exit(main())
