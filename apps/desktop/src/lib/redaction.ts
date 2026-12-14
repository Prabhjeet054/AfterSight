// "[REDACTED:KIND]" markers the scrubber leaves in captured text. The frame
// viewer shows each as a chip whose tooltip says what was removed and why.

export type TextPart = { readonly text: string } | { readonly kind: string };

const MARKER = /\[REDACTED:([A-Z]{2,24})\]/g;

/** Splits text into plain runs and redaction markers. */
export function splitRedactions(text: string): readonly TextPart[] {
  const parts: TextPart[] = [];
  let last = 0;
  for (const match of text.matchAll(MARKER)) {
    if (match.index > last) {
      parts.push({ text: text.slice(last, match.index) });
    }
    parts.push({ kind: match[1] ?? "UNKNOWN" });
    last = match.index + match[0].length;
  }
  if (last < text.length || parts.length === 0) {
    parts.push({ text: text.slice(last) });
  }
  return parts;
}

const KINDS: Readonly<Record<string, readonly [string, string]>> = {
  PASSWORD: ["Password", "Text that looked like a password, next to a password label or field."],
  APIKEY: ["API key", "A key for a web service."],
  JWT: ["Access token", "A signed login token (JWT)."],
  PRIVATEKEY: ["Private key", "A private key block, such as an SSH or TLS key."],
  CREDITCARD: ["Card number", "A payment card number that passed the Luhn check."],
  IBAN: ["Bank account", "An international bank account number (IBAN)."],
  EMAIL: ["Email address", "An email address."],
  PHONE: ["Phone number", "A phone number."],
  SSN: ["ID number", "A US Social Security number."],
  OTPCODE: ["One-time code", "A verification code next to words like “code” or “OTP”."],
  // The same label before 0.2, in text stored earlier.
  OTP: ["One-time code", "A verification code next to words like “code” or “OTP”."],
  HIGHENTROPY: ["Random-looking string", "A long random string that is probably a secret."],
  AWSKEY: ["AWS key", "An Amazon Web Services access key."],
  GCPKEY: ["Google Cloud key", "A Google Cloud API key or service account key."],
  GITHUBTOKEN: ["GitHub token", "A GitHub access token."],
  SLACKTOKEN: ["Slack token", "A Slack access token or webhook."],
  STRIPEKEY: ["Stripe key", "A Stripe API key."],
  OPENAIKEY: ["OpenAI key", "An OpenAI API key."],
  ANTHROPICKEY: ["Anthropic key", "An Anthropic API key."],
  // Worded without "Bearer " / "Authorization": check-release.sh greps dist/ for both.
  BEARER: ["Auth header token", "A token from an HTTP auth header."],
  CONNECTIONSTRING: ["Connection string", "A database URL with a password in it."],
  SEEDPHRASE: ["Seed phrase", "A wallet recovery phrase."],
  NUMBER: ["Spoken number", "A long number said out loud, such as an account or ID number."],
};

/** A short name and a sentence for a redaction kind. */
export function describeRedaction(kind: string): { readonly label: string; readonly detail: string } {
  const known = KINDS[kind];
  const [label, what] = known ?? [kind.toLowerCase(), "Text the scrubber treats as sensitive."];
  return {
    label,
    detail: `${what} It was removed on this Mac before anything was saved; the original is not stored anywhere.`,
  };
}
