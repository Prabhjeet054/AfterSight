// An answer as React text. Links and images become their label or alt text.
// Angle brackets stay characters: nothing here is parsed as HTML.

import { type ReactNode } from "react";

/** Renders a validated answer. Links and images are plain text, and HTML is not interpreted. */
export function AnswerText({ text }: { readonly text: string }) {
  const pieces = text.split("```");
  return (
    <div className="flex flex-col gap-2 text-sm leading-6 text-fg">
      {pieces.map((piece, index) =>
        index % 2 === 1 ? (
          <pre key={index} className="overflow-x-auto rounded-md bg-raised px-3 py-2">
            <code>{piece.replace(/^[^\n]*\n/, "")}</code>
          </pre>
        ) : (
          <Block key={index} text={piece} />
        ),
      )}
    </div>
  );
}

function Block({ text }: { readonly text: string }) {
  const lines = text.split("\n");
  const nodes: ReactNode[] = [];
  let paragraph: string[] = [];
  const flush = () => {
    if (paragraph.length === 0) {
      return;
    }
    nodes.push(
      <p key={nodes.length}>
        <Inline text={paragraph.join(" ")} />
      </p>,
    );
    paragraph = [];
  };
  for (const line of lines) {
    const heading = /^(#{1,3})\s+(.*)$/.exec(line);
    const item = /^[-*]\s+(.*)$/.exec(line);
    if (line.trim() === "") {
      flush();
    } else if (heading?.[2] !== undefined) {
      flush();
      nodes.push(
        <p key={nodes.length} className="font-semibold">
          <Inline text={heading[2]} />
        </p>,
      );
    } else if (item?.[1] !== undefined) {
      flush();
      nodes.push(
        <p key={nodes.length}>
          {"• "}
          <Inline text={item[1]} />
        </p>,
      );
    } else {
      paragraph.push(line);
    }
  }
  flush();
  return <>{nodes}</>;
}

const INLINE = [
  { kind: "image", source: "!\\[([^\\]]*)\\]\\([^)]*\\)" },
  { kind: "link", source: "\\[([^\\]]*)\\]\\([^)]*\\)" },
  { kind: "bold", source: "\\*\\*([^*]+)\\*\\*" },
  { kind: "code", source: "`([^`]+)`" },
] as const;

function Inline({ text }: { readonly text: string }) {
  const nodes: ReactNode[] = [];
  let at = 0;
  while (at < text.length) {
    let best: { readonly kind: (typeof INLINE)[number]["kind"]; readonly match: RegExpExecArray } | null = null;
    for (const candidate of INLINE) {
      const pattern = new RegExp(candidate.source, "g");
      pattern.lastIndex = at;
      const match = pattern.exec(text);
      if (match !== null && (best === null || match.index < best.match.index)) {
        best = { kind: candidate.kind, match };
      }
    }
    if (best === null) {
      nodes.push(text.slice(at));
      break;
    }
    if (best.match.index > at) {
      nodes.push(text.slice(at, best.match.index));
    }
    const label = best.match[1] ?? "";
    if (best.kind === "code") {
      nodes.push(
        <code key={nodes.length} className="rounded bg-raised px-1">
          {label}
        </code>,
      );
    } else if (best.kind === "bold") {
      nodes.push(
        <strong key={nodes.length} className="font-semibold">
          {label}
        </strong>,
      );
    } else {
      nodes.push(label);
    }
    at = best.match.index + best.match[0].length;
  }
  return <>{nodes}</>;
}
