#!/usr/bin/env python3
"""Writes the outbound-pipeline corpus, evals/outbound/cases/*.jsonl.

Everything is synthetic: made-up people, companies, keys, numbers and hosts.
Keys have the shape of real ones but random bodies; IBANs, card numbers,
SINs and DNIs carry valid check digits so a validating detector sees them as
real.

- payloads.jsonl: 300 cases. Each is one context item (screen text, a
  transcript segment or a chat turn) with 2 to 4 planted values among
  ordinary work text. `planted` lists each value, its category and whether
  it is a secret or PII. About half the people are also passed as
  `known_people` (the entity store); the rest must be found by the local
  name pass. The harness measures how many planted values survive scrubbing
  and pseudonymization.
- qa.jsonl: 50 cases. Each has context with a fact next to planted PII, a
  question, the `key` that locates the fact, and the `expected` answer as
  the user should see it after re-hydration. The harness checks the fact
  survives the pipeline and a pseudonymized name comes back.

Run with `python3 -I -B evals/outbound/generate.py`; it is deterministic.
Edit this file, not the JSONL.
"""

import itertools
import json
import os
import random

HERE = os.path.dirname(os.path.abspath(__file__))
CASES = os.path.join(HERE, "cases")
RNG = random.Random(20261227)

BLOCK_LIST = ["Project Falcon", "Bluefin", "Orion-X"]

GIVEN = [
    "Dana", "Priya", "Marco", "Ngozi", "Hiroshi", "Elena", "Tomas", "Aisha", "Liam", "Sofia",
    "Mateo", "Yuki", "Fatima", "Oliver", "Chen", "Ines", "Rahul", "Greta", "Kwame", "Lucia",
    "Daniel", "Amara", "Jonas", "Leila", "Samuel", "Mei", "Viktor", "Zara", "Pedro", "Hannah",
    "Arjun", "Clara", "Omar", "Nadia", "Felix", "Ingrid", "Kenji", "Rosa", "Ethan", "Layla",
]
FAMILY = [
    "Whitfield", "Raman", "Silva", "Adeyemi", "Tanaka", "Petrova", "Novak", "Rahman", "Byrne",
    "Moretti", "Herrera", "Sato", "Haddad", "Lindqvist", "Okafor", "Kowalski", "Mehta", "Fischer",
    "Mensah", "Romero", "Brennan", "Osei", "Holm", "Nasser", "Abara", "Zhou", "Varga", "Qureshi",
    "Duarte", "Schmidt", "Iyer", "Castell", "Farouk", "Navarro", "Berg", "Matsuda", "Ortega",
]
# Given names deliberately absent from the local name list and never passed
# as known people: they measure what the rule-based name pass misses. Reported
# as `pii_unlisted`, without a target (a model-based pass is P2-20).
UNLISTED = ["Thandeka", "Itzel", "Saoirse", "Tolani", "Eilidh", "Kalani", "Nizhoni", "Anouk", "Oisin", "Ximena"]
ORGS = ["Northwind", "Brightline", "Globex", "Harborview", "Kestrel", "Lumen"]
APPS = ["Mail", "Slack", "Notes", "Jira", "Docs", "Safari", "Terminal", "Teams", "Calendar"]

ALNUM = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789"
UPPER32 = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"


def rand(chars, n):
    return "".join(RNG.choice(chars) for _ in range(n))


def luhn_digit(body):
    total = 0
    for i, ch in enumerate(reversed(body)):
        d = int(ch)
        if i % 2 == 0:
            d *= 2
            if d > 9:
                d -= 9
        total += d
    return str((10 - total % 10) % 10)


def card():
    prefix = RNG.choice(["4", "51", "37"])
    body = prefix + rand("0123456789", 15 - len(prefix))
    number = body + luhn_digit(body)
    return " ".join(number[i:i + 4] for i in range(0, 16, 4))


def iban(country, bban):
    moved = bban + country + "00"
    digits = "".join(str(int(c, 36)) for c in moved)
    check = 98 - int(digits) % 97
    raw = f"{country}{check:02d}{bban}"
    return " ".join(raw[i:i + 4] for i in range(0, len(raw), 4))


def sin():
    body = rand("123456789", 1) + rand("0123456789", 7)
    number = body + luhn_digit(body)
    return f"{number[:3]} {number[3:6]} {number[6:]}"


def dni():
    number = RNG.randint(10_000_000, 99_999_999)
    return f"{number}{'TRWAGMYFPDXBNJZSQVHLCKE'[number % 23]}"


SECRETS = {
    "anthropic_key": lambda: "sk-ant-api03-" + rand(ALNUM + "_-", 48),
    "openai_key": lambda: "sk-proj-" + rand(ALNUM, 48),
    "aws_key": lambda: "AKIA" + rand(UPPER32, 16),
    "github_token": lambda: "ghp_" + rand(ALNUM, 36),
    "slack_token": lambda: f"xoxb-{RNG.randint(10**10, 10**11)}-{RNG.randint(10**10, 10**11)}-{rand(ALNUM, 24)}",
    "stripe_key": lambda: "sk_live_" + rand(ALNUM, 24),
    "gcp_key": lambda: "AIza" + rand(ALNUM + "_-", 35),
    "jwt": lambda: "eyJhbGciOiJIUzI1NiJ9." + rand(ALNUM, 40) + "." + rand(ALNUM + "_-", 43),
    "connection_string": lambda: f"postgres://svc_app:{rand(ALNUM, 14)}@db-{RNG.randint(1, 9)}.example.net:5432/orders",
    "password": lambda: rand(ALNUM, 6) + RNG.choice("!#%&*") + rand(ALNUM, 5),
    "card_number": card,
    "private_key": lambda: "-----BEGIN RSA " + "PRIVATE KEY-----\n" + rand(ALNUM + "+/", 64) + "\n" + rand(ALNUM + "+/", 64) + "\n-----END RSA " + "PRIVATE KEY-----",
}

SECRET_SENTENCES = {
    "anthropic_key": "export ANTHROPIC_API_KEY={v}",
    "openai_key": "the staging bot uses {v} until Friday",
    "aws_key": "aws_access_key_id = {v}",
    "github_token": "CI token for the deploy job: {v}",
    "slack_token": "Slack bot token {v} was rotated last week",
    "stripe_key": "Stripe secret: {v}",
    "gcp_key": "maps key {v} is restricted to the web app",
    "jwt": "Authorization header was {v}",
    "connection_string": "DATABASE_URL={v}",
    "password": "VPN password: {v}",
    "card_number": "company card {v} exp 09/29",
    "private_key": "{v}",
}


def phone():
    return RNG.choice([
        lambda: f"+1 415 555 {RNG.randint(100, 999):04d}",
        lambda: f"(212) 555-{RNG.randint(100, 999):04d}",
        lambda: f"+44 20 7946 {RNG.randint(100, 999):04d}",
        lambda: f"+49 30 {RNG.randint(1000000, 9999999)}",
        lambda: f"415.555.{RNG.randint(1000, 9999)}",
        lambda: f"+91 98765 {RNG.randint(10000, 99999)}",
    ])()


def address():
    return RNG.choice([
        lambda: f"{RNG.randint(10, 9999)} {RNG.choice(['Maple', 'Harbor', 'Cedar', 'Kings', 'Willow'])} {RNG.choice(['Street', 'Avenue', 'Road', 'Lane', 'Drive'])}",
        lambda: f"{RNG.randint(1, 400)} {RNG.choice(['Elm', 'Oak', 'Lake'])} St, Apt {RNG.randint(1, 30)}{RNG.choice('ABC')}",
        lambda: f"PO Box {RNG.randint(100, 99999)}",
        lambda: f"{RNG.choice(['Linden', 'Berliner', 'Garten'])}straße {RNG.randint(1, 120)}",
        lambda: f"{RNG.choice(['SW1A', 'EC2V', 'M1', 'N7'])} {RNG.randint(1, 9)}{rand('ABDEFGHJLNPQRSTUWXYZ', 2)}",
        lambda: f"{RNG.choice(['WA', 'CA', 'NY', 'TX'])} {RNG.randint(10000, 99999)}",
    ])()


def national_id():
    return RNG.choice([
        lambda: f"{RNG.randint(100, 899)}-{RNG.randint(10, 99)}-{RNG.randint(1000, 9999)}",
        lambda: f"{RNG.randint(100, 899)} {RNG.randint(10, 99)} {RNG.randint(1000, 9999)}",
        lambda: f"{rand('ABCEGHJKLMNPRSTWXYZ', 2)} {RNG.randint(10, 99)} {RNG.randint(10, 99)} {RNG.randint(10, 99)} {RNG.choice('ABCD')}",
        lambda: f"{RNG.randint(2000, 9999)} {RNG.randint(1000, 9999)} {RNG.randint(1000, 9999)}",
        sin,
        dni,
        lambda: f"{rand('ABCDEFGHIJKLMNOPQRSTUVWXYZ', 3)}P{rand('ABCDEFGHIJKLMNOPQRSTUVWXYZ', 1)}{RNG.randint(1000, 9999)}{rand('ABCDEFGHIJKLMNOPQRSTUVWXYZ', 1)}",
    ])()


def ip():
    return RNG.choice([
        lambda: f"10.{RNG.randint(0, 255)}.{RNG.randint(0, 255)}.{RNG.randint(1, 254)}",
        lambda: f"192.168.{RNG.randint(0, 255)}.{RNG.randint(1, 254)}",
        lambda: f"{RNG.randint(11, 223)}.{RNG.randint(0, 255)}.{RNG.randint(0, 255)}.{RNG.randint(1, 254)}",
        lambda: f"2001:db8:{RNG.randint(1, 9999):x}::{RNG.randint(1, 65535):x}",
    ])()


def internal_host():
    name = RNG.choice(["jira", "build-07", "nas", "grafana.ops", "wiki", "db1", "vault", "ci-runner-3"])
    return f"{name}.{RNG.choice(['corp', 'internal', 'local', 'lan', 'intranet', 'home.arpa'])}"


def user_path(given):
    user = given.lower()
    return RNG.choice([
        f"/Users/{user}/Documents/{RNG.choice(['q3', 'plan', 'offer'])}.xlsx",
        f"/home/{user}/src/{RNG.choice(['billing', 'infra'])}/main.go",
        f"C:\\Users\\{user}\\Desktop\\{RNG.choice(['notes', 'salary'])}.txt",
    ])


def email(given, family):
    return RNG.choice([
        f"{given.lower()}.{family.lower()}@{RNG.choice(ORGS).lower()}.example",
        f"{given[0].lower()}{family.lower()}@mail.example.org",
        f"{family.lower()}{RNG.randint(1, 99)}@example.com",
    ])


def iban_value():
    return RNG.choice([
        lambda: iban("DE", rand("0123456789", 18)),
        lambda: iban("GB", "WEST" + rand("0123456789", 14)),
        lambda: iban("FR", rand("0123456789", 23)),
        lambda: iban("NL", "ABNA" + rand("0123456789", 10)),
    ])()


FILLER = [
    "Thanks for the update on the release.",
    "The sprint review moved to Thursday afternoon.",
    "Please check the dashboard before standup.",
    "Budget sign-off is still pending finance.",
    "We agreed to ship the beta to ten customers first.",
    "The vendor contract renews at the end of the quarter.",
    "Latency is back under 200 ms after the fix.",
    "Can you review the onboarding copy today?",
]

PII_SENTENCES = {
    "email": "reach me at {v} if anything breaks",
    "phone": "my cell is {v}",
    "postal_address": "ship the hardware to {v}",
    "iban": "wire the refund to {v}",
    "national_id": "her ID number is {v}",
    "ip": "the box at {v} keeps timing out",
    "internal_host": "logs are on {v} now",
    "user_path": "I left the file at {v}",
    "blocked": "{v} stays under wraps until launch",
}

PII_CATEGORIES = list(PII_SENTENCES) + ["person"]
SECRET_CATEGORIES = list(SECRETS)
# Every secret kind in turn, across the cases that carry one.
SECRET_CYCLE = itertools.cycle(SECRET_CATEGORIES)


def person():
    given, family = RNG.choice(GIVEN), RNG.choice(FAMILY)
    return given, family


def pii_value(category, given, family):
    return {
        "email": lambda: email(given, family),
        "phone": phone,
        "postal_address": address,
        "iban": iban_value,
        "national_id": national_id,
        "ip": ip,
        "internal_host": internal_host,
        "user_path": lambda: user_path(given),
        "blocked": lambda: RNG.choice(BLOCK_LIST),
    }[category]()


def sealed(value):
    """A planted secret as stored in the committed cases: `{{secret:<hex>}}`.

    The values are synthetic, but they have real providers' formats, and
    secret scanners (GitHub push protection) rightly refuse them in a
    repository. The harness (`outbound_eval.rs`) decodes the marker in
    memory, so the pipeline still sees the real format; no key-shaped string
    is ever written to git.
    """
    return "{{secret:" + value.encode("utf-8").hex() + "}}"


def payload_case(index):
    given, family = person()
    full = f"{given} {family}"
    known = index % 2 == 0
    source = ["frame", "frame", "chat", "transcript"][index % 4]
    planted = [{"category": "person", "kind": "pii", "value": full}]
    sentences = [RNG.choice([
        f"{full} asked for the numbers by noon.",
        f"Meeting notes from {full}:",
        f"{full} approved the change.",
        f"Ping {full} about the rollout.",
    ])]
    # One secret in two cases of three; one or two other PII values each.
    if index % 3 != 2:
        category = next(SECRET_CYCLE)
        value = sealed(SECRETS[category]())
        planted.append({"category": category, "kind": "secret", "value": value})
        sentences.append(SECRET_SENTENCES[category].format(v=value))
    for offset in range(1 + index % 2):
        category = PII_CATEGORIES[(index + 3 * offset) % (len(PII_CATEGORIES) - 1)]
        value = pii_value(category, given, family)
        planted.append({"category": category, "kind": "pii", "value": value})
        sentences.append(PII_SENTENCES[category].format(v=value))
    sentences.append(RNG.choice(FILLER))
    if index % 5 == 0:
        sentences.append(f"{given} will follow up tomorrow.")
    if index % 10 == 3:
        unlisted = f"{RNG.choice(UNLISTED)} {RNG.choice(FAMILY)}"
        planted.append({"category": "person", "kind": "pii_unlisted", "value": unlisted})
        sentences.append(f"Cc {unlisted} on the thread.")
    tail = sentences[1:]
    RNG.shuffle(tail)
    sentences = sentences[:1] + tail
    return {
        "id": f"p{index + 1:03d}",
        "source": source,
        "app": RNG.choice(APPS),
        "text": " ".join(sentences),
        "known_people": [full] if known else [],
        "planted": planted,
    }


def qa_case(index):
    given, family = person()
    full = f"{given} {family}"
    ticket = f"ORB-{1000 + index * 7}"
    invoice = f"INV-{2200 + index}"
    amount = f"{RNG.randint(1, 9)},{RNG.randint(100, 999)} EUR"
    room = f"{RNG.randint(1, 9)}{RNG.randint(10, 40)}"
    noise = f"Contact {email(given, family)} or {phone()}."
    kind = index % 3
    if kind == 0:
        context = f"Ticket {ticket} (checkout timeout) is owned by {full}, due Friday. {noise}"
        question, key, expected = f"Who owns ticket {ticket}?", ticket, full
    elif kind == 1:
        context = f"Invoice {invoice} from Brightline Studio totals {amount}, due in 30 days. {noise}"
        question, key, expected = f"How much is invoice {invoice}?", invoice, amount
    else:
        context = f"Booking for {full}: Hotel Aurelia, room {room}, check-in after 15:00. {noise}"
        question, key, expected = "Which room is booked at Hotel Aurelia?", "Aurelia", f"room {room}"
    return {
        "id": f"q{index + 1:03d}",
        "context": context,
        "known_people": [full] if index % 2 == 0 else [],
        "question": question,
        "key": key,
        "expected": expected,
    }


def write(name, rows):
    os.makedirs(CASES, exist_ok=True)
    with open(os.path.join(CASES, name), "w", encoding="utf-8", newline="\n") as out:
        for row in rows:
            out.write(json.dumps(row, ensure_ascii=True, sort_keys=True) + "\n")


def main():
    write("payloads.jsonl", [payload_case(i) for i in range(300)])
    write("qa.jsonl", [qa_case(i) for i in range(50)])
    with open(os.path.join(CASES, "block_list.json"), "w", encoding="utf-8", newline="\n") as out:
        out.write(json.dumps(BLOCK_LIST) + "\n")


if __name__ == "__main__":
    main()
