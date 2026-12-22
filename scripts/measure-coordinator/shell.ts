interface ShellSegment {
  words: string[];
  inputs: string[];
}

interface HereDocument {
  delimiter: string;
  stripTabs: boolean;
}

function unquote(token: string): string {
  return token.replace(/'[^']*'|"(?:\\[\s\S]|[^"\\])*"|\\[\s\S]/g, (part) => {
    if (part.startsWith("'")) return part.slice(1, -1);
    if (part.startsWith('"'))
      return part
        .slice(1, -1)
        .replace(/\\([$`"\\\n])/g, (_: string, char: string) =>
          char === "\n" ? "" : char,
        );

    return part === "\\\n" ? "" : part.slice(1);
  });
}

function skipHereDocuments(
  source: string,
  start: number,
  documents: HereDocument[],
): number {
  for (const { delimiter, stripTabs } of documents) {
    let line: string;
    do {
      const newline = source.indexOf("\n", start);
      if (newline < 0) return source.length;
      line = source.slice(start, newline);
      if (stripTabs) line = line.replace(/^\t+/, "");
      start = newline + 1;
    } while (line !== delimiter);
  }

  return start;
}

function addOperand(
  segment: ShellSegment,
  redirect: string | undefined,
  word: string,
): void {
  if (!redirect) segment.words.push(word);
  if (redirect === "<") segment.inputs.push(word);
}

export function shellSegments(source: string): ShellSegment[] {
  const lexer =
    /#[^\n]*|\n|\d*(?:<<<|<<-?|>>|<>|>&|<&|[<>])|&&|\|\||[;|&]|[^\S\n]+|(?:'[^']*'|"(?:\\[\s\S]|[^"\\])*"|\\[\s\S]|[^\s'"\\;&|<>])+/gy;
  const segments: ShellSegment[] = [];
  const documents: HereDocument[] = [];
  let segment: ShellSegment = { words: [], inputs: [] };
  let redirect: string | undefined;
  for (let match = lexer.exec(source); match; match = lexer.exec(source)) {
    const raw = match[0];
    if (/^(?:&&|\|\||[;|&\n])$/.test(raw)) {
      if (segment.words.length) segments.push(segment);
      segment = { words: [], inputs: [] };
      redirect = undefined;
      if (raw === "\n")
        lexer.lastIndex = skipHereDocuments(
          source,
          lexer.lastIndex,
          documents.splice(0),
        );
      continue;
    }
    if (/^(?:#|\s)/.test(raw)) continue;
    if (/^\d*[<>]/.test(raw)) {
      redirect = raw.replace(/^\d+/, "");
      continue;
    }
    const word = unquote(raw);
    if (redirect === "<<" || redirect === "<<-")
      documents.push({ delimiter: word, stripTabs: redirect === "<<-" });
    addOperand(segment, redirect, word);
    redirect = undefined;
  }
  if (segment.words.length) segments.push(segment);

  return segments;
}
