# Generates the fake corpus. Not part of the test binary.
import hashlib
import math
import pathlib
import random
from collections import Counter

root = pathlib.Path(__file__).resolve().parent
words = (root.parents[1] / "data" / "bip39-english.txt").read_text().splitlines()
assert len(words) == 2048
rng = random.Random(10)
alnum = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789"
b32 = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"


def shannon(value: str) -> float:
    total = len(value)
    entropy = 0.0
    for count in Counter(value).values():
        probability = count / total
        entropy -= probability * math.log2(probability)
    return entropy


def rand(n: int, alphabet: str = alnum) -> str:
    return "".join(rng.choice(alphabet) for _ in range(n))


def entropy_token(n: int = 24) -> str:
    alphabet = list(alnum)
    for _ in range(200):
        rng.shuffle(alphabet)
        value = "".join(alphabet[:n])
        mixed = (
            any(char.islower() for char in value)
            and any(char.isupper() for char in value)
            and any(char.isdigit() for char in value)
        )
        if mixed and shannon(value) >= 4.2:
            return value
    raise SystemExit(f"no entropy token of length {n}")


def mnemonic(entropy: bytes) -> str:
    checksum_bits = (len(entropy) * 8) // 32
    digest = hashlib.sha256(entropy).digest()
    bits = "".join(f"{byte:08b}" for byte in entropy)
    bits += "".join(f"{byte:08b}" for byte in digest)[:checksum_bits]
    return " ".join(words[int(bits[index : index + 11], 2)] for index in range(0, len(bits), 11))


def luhn_ok(number: str) -> bool:
    digits = [int(char) for char in number if char.isdigit()]
    total = 0
    alternate = False
    for digit in reversed(digits):
        if alternate:
            digit *= 2
            if digit > 9:
                digit -= 9
        total += digit
        alternate = not alternate
    return total % 10 == 0


def finish_luhn(prefix: str) -> str:
    for check in range(10):
        candidate = prefix + str(check)
        if luhn_ok(candidate):
            return candidate
    raise SystemExit("no luhn digit")


def iban_ok(value: str) -> bool:
    compact = value.replace(" ", "").upper()
    rearranged = compact[4:] + compact[:4]
    digits = "".join(char if char.isdigit() else str(ord(char) - 55) for char in rearranged)
    return int(digits) % 97 == 1


def make_iban(country: str, bban: str) -> str:
    rearranged = bban + country + "00"
    digits = "".join(char if char.isdigit() else str(ord(char) - 55) for char in rearranged)
    check = 98 - (int(digits) % 97)
    return f"{country}{check:02d}{bban}"


# Inserted after provider prefixes. The space stops URL userinfo from matching across
# the break. The corpus test strips this before scoring.
GAP = "~ ~"

# Longest first. `add` inserts GAP after each match.
SHIELDS = (
    "-----BEGIN ",
    "-----END ",
    "mongodb+srv://",
    "postgresql://",
    "sk-ant-api03-",
    "github_pat_",
    "mongodb://",
    "postgres://",
    "sk-proj-",
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "rk_test_",
    "pk_live_",
    "pk_test_",
    "sk-live-",
    "sk-test-",
    "rediss://",
    "https://",
    "mysql://",
    "redis://",
    "amqp://",
    "Bearer ",
    "xoxb-",
    "xoxa-",
    "xoxp-",
    "xoxr-",
    "xoxs-",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "AKIA",
    "ASIA",
    "AIza",
    "eyJ",
    "sk-",
)


def shield(text: str) -> str:
    pieces = []
    index = 0
    while index < len(text):
        prefix = next((item for item in SHIELDS if text.startswith(item, index)), None)
        if prefix is None:
            pieces.append(text[index])
            index += 1
            continue
        pieces.append(prefix)
        pieces.append(GAP)
        index += len(prefix)
    return "".join(pieces)


positives = [
    "# fake test values, not real credentials",
    "# '~ ~' is removed by the corpus test before scoring",
]


def add(line: str) -> None:
    positives.append(shield(line))


for _ in range(6):
    add("sk-proj-" + rand(40))
for _ in range(4):
    add("sk-live-" + rand(24))
for _ in range(3):
    add("sk-test-" + rand(20))
add("sk-" + rand(48))
openai = "sk-proj-" + rand(32)
add(f"export OPENAI_API_KEY={openai}\t{openai}")

for _ in range(8):
    add("sk-ant-api03-" + rand(40))

for prefix in ("AKIA", "ASIA"):
    for _ in range(6):
        add(prefix + rand(16, b32))

for _ in range(8):
    add("AIza" + rand(35, alnum + "_-"))

for prefix in ("ghp_", "gho_", "ghu_", "ghs_", "ghr_"):
    add(prefix + rand(36))
for _ in range(4):
    add("github_pat_" + rand(40, alnum + "_"))

for kind in "baprs":
    add(f"xox{kind}-" + rand(24))

for prefix in ("sk_live_", "sk_test_", "rk_live_", "rk_test_", "pk_live_", "pk_test_"):
    add(prefix + rand(24))

header = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9"
for _ in range(8):
    add(f"{header}.eyJ{rand(16)}.{rand(24)}")

for _ in range(8):
    add("Bearer " + rand(24))

add("postgres://u:p@host/db")
add("postgresql://app:secret@localhost:5432/app")
add("mysql://root:root@127.0.0.1/db")
add("mongodb://user:pass@mongo.internal/db")
add("mongodb+srv://user:pass@cluster.example/db")
add("redis://default:secret@redis:6379/0")
add("rediss://default:secret@redis:6380/0")
add("amqp://guest:guest@rabbit/vhost")
add("see postgres://ada:hunter2@db.internal:5432/app.\thunter2")
add("https://user:pass@files.example/private\tuser:pass")

for kind in ("RSA PRIVATE KEY", "PRIVATE KEY", "OPENSSH PRIVATE KEY", "EC PRIVATE KEY"):
    body = rand(40)
    add(f"-----BEGIN {kind}----- {body} -----END {kind}-----\t{body}")

cards = [
    finish_luhn(prefix)
    for prefix in (
        "411111111111111",
        "424242424242424",
        "555555555555444",
        "37828224631000",
        "601111111111111",
    )
]
for _ in range(6):
    cards.append(finish_luhn("4" + "".join(str(rng.randrange(10)) for _ in range(14))))
for card in cards:
    assert luhn_ok(card)
    add(card)
    add(" ".join(card[index : index + 4] for index in range(0, len(card), 4)))
    add("-".join(card[index : index + 4] for index in range(0, len(card), 4)))

for item in (
    "GB82WEST12345698765432",
    "DE89370400440532013000",
    "FR1420041010050500013M02606",
    "GR1601101250000000012300695",
    "CH9300762011623852957",
):
    assert iban_ok(item), item
    add(item)
    add(" ".join(item[index : index + 4] for index in range(0, len(item), 4)))

for country, bban in (("NL", "ABNA0417164300"), ("BE", "685390075470")):
    made = make_iban(country, bban)
    assert iban_ok(made), made
    add(made)

for local, domain in (
    ("ada", "example.com"),
    ("grace", "example.org"),
    ("alan", "example.net"),
    ("linus", "test.invalid"),
    ("first.last", "example.com"),
    ("user+tag", "example.org"),
    ("qa", "fake.test"),
    ("billing", "example.com"),
    ("noreply", "example.net"),
    ("dev.null", "example.org"),
):
    add(f"{local}@{domain}")
add("reach ada.lovelace+notes@example.com today\tada.lovelace+notes@example.com")

for phone in (
    "+1 415 555 2671",
    "+44 20 7946 0958",
    "+14155552671",
    "(415) 555-2671",
    "(212) 555-0199",
    "415-555-2671",
    "415.555.2671",
    "415 555 2671",
    "202-555-0148",
    "650-555-0100",
):
    add(phone)

for ssn in (
    "123-45-6789",
    "078-05-1120",
    "219-09-9999",
    "321-54-9876",
    "111-22-3333",
    "401-23-4567",
    "512-34-5678",
    "623-45-6780",
):
    add(ssn)

for text, payload in (
    ("Your code is 482913", "482913"),
    ("verification code: 493021", "493021"),
    ("verification code is 102938", "102938"),
    ("2fa: 493021", "493021"),
    ("pin is 493021", "493021"),
    ("otp is 102938", "102938"),
    ("one-time code: 445566", "445566"),
    ("password=hunter2", "hunter2"),
    ("password: swordfish", "swordfish"),
    ("password is swordfish", "swordfish"),
    ("passcode=998877", "998877"),
    ("secret=not-for-logs", "not-for-logs"),
    ("passwd: letmein", "letmein"),
    ('password="hunter2"', "hunter2"),
    ("api_key=fakekey123456", "fakekey123456"),
    ("apikey: fakekey123456", "fakekey123456"),
    ("access_token=fakekey123456", "fakekey123456"),
    ("client_secret=fakekey123456", "fakekey123456"),
    ("secret_key=fakekey123456", "fakekey123456"),
    ("pwd=hunter2", "hunter2"),
):
    add(f"{text}\t{payload}")

for length in (24, 32):
    for _ in range(8):
        add(entropy_token(length))

for byte in (0, 1, 7, 16, 32, 127):
    add(mnemonic(bytes([byte]) * 16))
for byte in (0, 255, 7, 42):
    add(mnemonic(bytes([byte]) * 32))

negatives = ["# ordinary UI text that standard scrubbing must leave unchanged"]


def add_negative(line: str) -> None:
    negatives.append(line)


for line in (
    "The quick brown fox jumps over the lazy dog.",
    "Enter your password to continue.",
    "The secret of good design is restraint.",
    "The pin is on the map.",
    "Your password is required.",
    "2fa is enabled in settings.",
    "Verification is complete.",
    "Pinned the note to the top of the board.",
    "A code review landed this morning.",
    "Build finished in under a second.",
    "No frames were dropped during the walk.",
    "Capture stays stopped until recovery is explicit.",
    "Health is the time of the last persisted frame.",
    "Window titles are truncated after scrubbing.",
    "Search returned twenty frames from yesterday.",
    "The menu bar stays visible while recording.",
    "Idle capture waits thirty seconds.",
    "Unchanged frames are skipped.",
    "JPEG quality is seventy.",
    "Retention keeps thirty days of frames.",
    'fn main() { println!("hello"); }',
    "let value = items.iter().map(|item| item.count).sum::<u32>();",
    "const MAX_FRAMES: usize = 256;",
    "if distance <= 4 { return Skip::Unchanged; }",
    "pub struct FrameId(u128);",
    "match source { TextSource::Ax => 1, TextSource::Ocr => 2, TextSource::None => 0 }",
    'tracing::info!(component = "capture");',
    "assert_eq!(mode, 0o600);",
    "for index in 0..20 { handles.push(index); }",
    'return Err(CoreError::config("tracing is already initialized"));',
    "https://example.com/docs?page=2&lang=en",
    "https://example.com/a?page=2&utm_source=docs&view=list",
    "see token=abc on the page",
    "prefix sk-live-short is truncated",
    "ghp_tooshort is not a token",
    "AIzaTooShort",
    "AKIA_NOT_A_KEY",
    "4111 1111 1111 1112",
    "4111111111111112",
    "550e8400-e29b-41d4-a716-446655440000",
    "0123456789abcdef0123456789abcdef01234567",
    "deadbeefcafebabe0123456789abcdef01234567",
    "2024-11-28",
    "2024-11-28T10:15:00Z",
    "01/02/2026",
    "order 100200300",
    "price $19.99",
    "color #c0ffee",
    "version 1.84.2",
    "ip 192.168.1.20",
    "port 5432",
    "build-17",
    "frame 42 skipped because the image was unchanged",
    '{"page":2,"limit":20,"ok":true}',
    "path /Users/example/Projects/AfterSight/README.md",
    "-----BEGIN CERTIFICATE-----",
    "not a key: sk-",
    "phone extension 1234",
    "year range 1999-2001",
    "hex color ff00aa",
):
    add_negative(line)

for index in range(80):
    add_negative(f"Frame {index} was unchanged, so the walker skipped it at step {index + 3}.")
    add_negative(f"let count_{index}: u32 = {index};")
for index in range(20):
    add_negative(f"Meeting notes {index}: discuss the roadmap, then adjourn.")
    add_negative(f"Button label {index}")
    add_negative(f"Sort by column {index} ascending")


def unique(lines: list[str]) -> list[str]:
    seen = set()
    kept = []
    for line in lines:
        if line.startswith("#") or line not in seen:
            if not line.startswith("#"):
                seen.add(line)
            kept.append(line)
    return kept


positives = unique(positives)
negatives = unique(negatives)
print("positives", sum(1 for line in positives if not line.startswith("#")))
print("negatives", sum(1 for line in negatives if not line.startswith("#")))
(root / "positives.txt").write_text("\n".join(positives) + "\n")
(root / "negatives.txt").write_text("\n".join(negatives) + "\n")
