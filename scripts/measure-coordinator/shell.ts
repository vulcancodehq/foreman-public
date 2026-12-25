export interface ShellSegment {
  words: string[];
  inputs: string[];
  outputs: string[];
  substitutions: Pipeline[];
  group: Pipeline[];
}

export type Pipeline = ShellSegment[];

interface HereDocument {
  delimiter: string;
  stripTabs: boolean;
}

function emptySegment(): ShellSegment {
  return { words: [], inputs: [], outputs: [], substitutions: [], group: [] };
}

function hasContent(segment: ShellSegment): boolean {
  return Object.values(segment).some((part: unknown[]) => part.length > 0);
}

function match(pattern: RegExp, source: string, at: number) {
  pattern.lastIndex = at;

  return pattern.exec(source)?.[0];
}

class Parser {
  private at = 0;
  private readonly source: string;

  constructor(source: string) {
    this.source = source;
  }

  parse(closer?: ")"): Pipeline[] {
    const list = new CommandList();
    while (this.at < this.source.length) {
      const start = this.at;
      const space = match(/(?:[^\S\n]|\\\n)+|#[^\n]*/y, this.source, start);
      const redirect = match(
        /\d*(?:<<<|<<-?|>>|<>|>&|<&|>\||[<>])|&>>?/y,
        this.source,
        start,
      );
      const operator = match(/&&|\|\||\|&|[;|&\n)]/y, this.source, start);
      this.at += [space, redirect, operator].find(Boolean)?.length ?? 0;
      if (space) continue;
      if (redirect) list.redirect = redirect;
      else if (operator === ")" && closer) return list.finish();
      else if (operator) this.separate(list, operator);
      else this.operand(list);
    }

    return list.finish();
  }

  private operand(list: CommandList): void {
    if (this.source[this.at] === "(") this.group(list);
    else list.addWord(this.word(list.segment));
  }

  private separate(list: CommandList, operator: string): void {
    if (operator === "\n") this.skipHereDocuments(list.documents.splice(0));
    if (operator === "\n" && list.awaitsStage()) return;
    list.endSegment();
    if (!/^\|&?$/.test(operator)) list.endPipeline();
  }

  private group(list: CommandList): void {
    this.at++;
    const nested = this.parse(")");
    if (list.redirect) {
      list.segment.substitutions.push(...nested);
      list.redirect = undefined;
    } else list.segment.group.push(...nested);
  }

  private word(segment: ShellSegment): string {
    let word = "";
    for (;;) {
      const plain = match(/[^\s'"\\;&|<>()$`]+/y, this.source, this.at);
      if (plain) {
        word += plain;
        this.at += plain.length;
        continue;
      }
      const char = this.source[this.at];
      if (char === "'") word += this.singleQuoted();
      else if (char === '"') word += this.doubleQuoted(segment);
      else if (char === "\\") word += this.escaped(/[\s\S]/);
      else if (char === "$" || char === "`") word += this.expansion(segment);
      else if (char === "(" && word) word += this.parentheses();
      else return word;
    }
  }

  private singleQuoted(): string {
    const end = this.source.indexOf("'", this.at + 1);
    const text = this.source.slice(this.at + 1, end < 0 ? undefined : end);
    this.at += text.length + 2;

    return text;
  }

  private doubleQuoted(segment: ShellSegment): string {
    let text = "";
    this.at++;
    while (this.at < this.source.length) {
      const char = this.source[this.at] ?? "";
      if (char === '"') {
        this.at++;
        break;
      }
      if (char === "\\") text += this.escaped(/[$`"\\\n]/);
      else if (char === "$" || char === "`") text += this.expansion(segment);
      else {
        text += char;
        this.at++;
      }
    }

    return text;
  }

  private escaped(special: RegExp): string {
    const char = this.source[this.at + 1] ?? "";
    this.at += 2;
    if (char === "\n") return "";

    return special.test(char) ? char : `\\${char}`;
  }

  private expansion(segment: ShellSegment): string {
    const rest = match(/`|\$\(\(|\$\(|\$\{|\$/y, this.source, this.at);
    if (rest === "`") return this.backquoted(segment);
    if (rest === "$((") {
      const start = this.at;
      this.at++;
      const text = this.parentheses();
      if (text.endsWith("))")) return `$${text}`;
      this.at = start;
    }
    if (rest === "$((" || rest === "$(") {
      this.at += 2;
      segment.substitutions.push(...this.parse(")"));

      return "$()";
    }
    const text =
      match(/\$\{(?:\\[\s\S]|[^\\}])*\}/y, this.source, this.at) ?? "$";
    this.at += text.length;

    return text;
  }

  private backquoted(segment: ShellSegment): string {
    const text = match(/`(?:\\[\s\S]|[^\\`])*`?/y, this.source, this.at) ?? "`";
    this.at += text.length;
    const command = text.replace(/^`|`$/g, "").replace(/\\([$`\\])/g, "$1");
    segment.substitutions.push(...parseShell(command));

    return "$()";
  }

  private parentheses(): string {
    const start = this.at;
    let depth = 0;
    do {
      const char = this.source[this.at++];
      if (char === "(") depth++;
      if (char === ")") depth--;
    } while (depth > 0 && this.at < this.source.length);

    return this.source.slice(start, this.at);
  }

  private skipHereDocuments(documents: HereDocument[]): void {
    for (const { delimiter, stripTabs } of documents) {
      let line: string;
      do {
        const newline = this.source.indexOf("\n", this.at);
        const end = newline < 0 ? this.source.length : newline;
        line = this.source.slice(this.at, end);
        if (stripTabs) line = line.replace(/^\t+/, "");
        this.at = Math.min(end + 1, this.source.length);
      } while (line !== delimiter && this.at < this.source.length);
    }
  }
}

class CommandList {
  segment = emptySegment();
  redirect: string | undefined;
  readonly documents: HereDocument[] = [];
  private pipeline: Pipeline = [];
  private readonly pipelines: Pipeline[] = [];

  addWord(word: string): void {
    const redirect = this.redirect;
    this.redirect = undefined;
    if (!redirect) {
      this.segment.words.push(word);

      return;
    }
    const operator = redirect.replace(/^\d+/, "");
    const descriptor = redirect.slice(0, -operator.length);
    if (operator === "<<" || operator === "<<-")
      this.documents.push({ delimiter: word, stripTabs: operator === "<<-" });
    else if (operator.endsWith("&") && /^(?:\d+-?|-)$/.test(word)) return;
    else if (["<", "<<<"].includes(operator) && /^0?$/.test(descriptor))
      this.segment.inputs.push(word);
    else if (
      [">", ">>", ">|", ">&", "&>", "&>>"].includes(operator) &&
      /^1?$/.test(descriptor)
    )
      this.segment.outputs.push(word);
  }

  awaitsStage(): boolean {
    return this.pipeline.length > 0 && !hasContent(this.segment);
  }

  endSegment(): void {
    if (hasContent(this.segment)) this.pipeline.push(this.segment);
    this.segment = emptySegment();
    this.redirect = undefined;
  }

  endPipeline(): void {
    if (this.pipeline.length) this.pipelines.push(this.pipeline);
    this.pipeline = [];
  }

  finish(): Pipeline[] {
    this.endSegment();
    this.endPipeline();

    return this.pipelines;
  }
}

export function parseShell(source: string): Pipeline[] {
  return new Parser(source).parse();
}

export function flattenSegments(pipelines: Pipeline[]): ShellSegment[] {
  return pipelines
    .flat()
    .flatMap((segment) => [
      ...flattenSegments(segment.substitutions),
      ...flattenSegments(segment.group),
      ...(segment.words.length ? [segment] : []),
    ]);
}
