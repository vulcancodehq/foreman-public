/** Executes the GraphQL subset that Foreman's clients send. An unknown field is an error. */
export type Arguments = Readonly<Record<string, unknown>>;
type Resolver = (args: Arguments) => unknown;

/** An object of the schema. Each field is a value or a resolver of its arguments. */
export class GraphqlObject {
  readonly typename: string;
  readonly fields: Readonly<Record<string, unknown>>;

  constructor(typename: string, fields: Readonly<Record<string, unknown>>) {
    this.typename = typename;
    this.fields = fields;
  }
}

/** Fails one field, which becomes null, with the type that GitHub reports. */
export class GraphqlError extends Error {
  readonly type: "NOT_FOUND" | "UNPROCESSABLE" | "FORBIDDEN" | "STALE_DATA";

  constructor(type: GraphqlError["type"], message: string) {
    super(message);
    this.type = type;
  }
}

/** Refuses the whole document, as GitHub does for a syntax error or an unknown field. */
class DocumentError extends Error {}

interface Variable {
  variable: string;
}

interface Field {
  kind: "field";
  name: string;
  alias: string;
  args: Record<string, unknown>;
  selections: Selection[];
}

interface Fragment {
  kind: "fragment";
  on: string;
  selections: Selection[];
}

type Selection = Field | Fragment;

interface Operation {
  type: "query" | "mutation";
  selections: Selection[];
}

const TOKEN_RE =
  /[\s,]+|"((?:[^"\\]|\\.)*)"|(\.\.\.|[{}()[\]:$!=])|(-?\d+)|([A-Za-z_]\w*)/gy;
const NAME_RE = /^[A-Za-z_]\w*$/;

class EnumValue {
  readonly name: string;

  constructor(name: string) {
    this.name = name;
  }
}

function tokenize(source: string): string[] {
  const tokens: string[] = [];
  TOKEN_RE.lastIndex = 0;
  while (TOKEN_RE.lastIndex < source.length) {
    const match = TOKEN_RE.exec(source);
    if (!match) throw new DocumentError("Syntax error in the document");
    if (match[0].trim().replaceAll(",", "") !== "") tokens.push(match[0]);
  }

  return tokens;
}

class Parser {
  readonly #tokens: string[];
  #position = 0;

  constructor(source: string) {
    this.#tokens = tokenize(source);
  }

  #peek(): string {
    return this.#tokens[this.#position] ?? "";
  }

  #next(): string {
    this.#position += 1;

    return this.#tokens[this.#position - 1] ?? "";
  }

  #accept(token: string): boolean {
    if (this.#peek() !== token) return false;
    this.#position += 1;

    return true;
  }

  #expect(token: string): void {
    if (!this.#accept(token))
      throw new DocumentError(`Expected ${token}, found ${this.#peek()}`);
  }

  #name(): string {
    const name = this.#next();
    if (!NAME_RE.test(name)) throw new DocumentError("Expected a name");

    return name;
  }

  operation(): Operation {
    const mutation = this.#accept("mutation");
    if (!mutation) this.#accept("query");
    if (NAME_RE.test(this.#peek())) this.#name();
    if (this.#accept("(")) while (!this.#accept(")")) this.#skipDefinition();
    const selections = this.#selections();
    if (this.#peek() !== "")
      throw new DocumentError("Expected one operation in the document");

    return { type: mutation ? "mutation" : "query", selections };
  }

  #skipDefinition(): void {
    if (this.#next() === "")
      throw new DocumentError("Unterminated variable definitions");
  }

  #selections(): Selection[] {
    const selections: Selection[] = [];
    this.#expect("{");
    do selections.push(this.#selection());
    while (!this.#accept("}"));

    return selections;
  }

  #selection(): Selection {
    if (this.#accept("...")) {
      this.#expect("on");

      return {
        kind: "fragment",
        on: this.#name(),
        selections: this.#selections(),
      };
    }
    const first = this.#name();
    const name = this.#accept(":") ? this.#name() : first;

    return {
      kind: "field",
      alias: first,
      name,
      args: this.#accept("(") ? this.#pairs(")") : {},
      selections: this.#peek() === "{" ? this.#selections() : [],
    };
  }

  #pairs(end: string): Record<string, unknown> {
    const pairs: Record<string, unknown> = {};
    while (!this.#accept(end)) {
      const name = this.#name();
      this.#expect(":");
      pairs[name] = this.#value();
    }

    return pairs;
  }

  #value(): unknown {
    if (this.#accept("$")) return { variable: this.#name() } satisfies Variable;
    if (this.#accept("{")) return this.#pairs("}");
    if (this.#accept("[")) {
      const items: unknown[] = [];
      while (!this.#accept("]")) items.push(this.#value());

      return items;
    }
    const token = this.#next();
    if (token.startsWith('"') || /^-?\d/.test(token)) return JSON.parse(token);
    const literals = new Map([
      ["true", true],
      ["false", false],
      ["null", null],
    ]);

    return literals.has(token) ? literals.get(token) : new EnumValue(token);
  }
}

const isResolver = (value: unknown): value is Resolver =>
  typeof value === "function";

const isObject = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null;

function substitute(value: unknown, variables: Arguments): unknown {
  if (value instanceof EnumValue) return value.name;
  if (Array.isArray(value))
    return value.map((item) => substitute(item, variables));
  if (!isObject(value)) return value;
  if (typeof value.variable === "string") return variables[value.variable];

  return Object.fromEntries(
    Object.entries(value).map(([key, item]) => [
      key,
      substitute(item, variables),
    ]),
  );
}

interface ReportedError {
  type: string;
  path: string[];
  message: string;
}

class Execution {
  readonly errors: ReportedError[] = [];
  readonly #variables: Arguments;

  constructor(variables: Arguments) {
    this.#variables = variables;
  }

  async select(
    target: GraphqlObject,
    selections: readonly Selection[],
    path: readonly string[],
  ): Promise<Record<string, unknown>> {
    const result: Record<string, unknown> = {};
    for (const selection of selections) {
      if (selection.kind === "field")
        result[selection.alias] = await this.#field(target, selection, path);
      else if (selection.on === target.typename)
        Object.assign(
          result,
          await this.select(target, selection.selections, path),
        );
    }

    return result;
  }

  async #field(
    target: GraphqlObject,
    field: Field,
    parent: readonly string[],
  ): Promise<unknown> {
    if (field.name === "__typename") return target.typename;
    if (!Object.hasOwn(target.fields, field.name))
      throw new DocumentError(
        `Field '${field.name}' doesn't exist on type '${target.typename}'`,
      );
    const path = [...parent, field.alias];
    const args = Object.fromEntries(
      Object.entries(field.args).map(([name, value]) => [
        name,
        substitute(value, this.#variables),
      ]),
    );
    const value = target.fields[field.name];
    try {
      const resolved: unknown = isResolver(value) ? await value(args) : value;

      return await this.#complete(resolved, field, path);
    } catch (error) {
      if (!(error instanceof GraphqlError)) throw error;
      this.errors.push({ type: error.type, path, message: error.message });

      return null;
    }
  }

  async #complete(
    value: unknown,
    field: Field,
    path: readonly string[],
  ): Promise<unknown> {
    if (value === undefined || value === null) return null;
    if (Array.isArray(value)) {
      const items: unknown[] = [];
      for (const item of value)
        items.push(await this.#complete(item, field, path));

      return items;
    }
    const isLeaf = !(value instanceof GraphqlObject);
    if (isLeaf !== (field.selections.length === 0))
      throw new DocumentError(`Field '${field.name}' has the wrong selections`);

    return isLeaf ? value : this.select(value, field.selections, path);
  }
}

export interface GraphqlReply {
  data?: Record<string, unknown>;
  errors?: { message: string; type?: string; path?: string[] }[];
}

/** Resolves `source` against the root objects. Mutations run in document order. */
export async function executeGraphql(
  source: string,
  variables: Arguments,
  roots: Readonly<Record<"query" | "mutation", GraphqlObject>>,
): Promise<GraphqlReply> {
  try {
    const { type, selections } = new Parser(source).operation();
    const execution = new Execution(variables);
    const data = await execution.select(roots[type], selections, []);
    const { errors } = execution;

    return errors.length > 0 ? { data, errors } : { data };
  } catch (error) {
    if (!(error instanceof DocumentError)) throw error;

    return { errors: [{ message: error.message }] };
  }
}

const offsetOf = (cursor: unknown) =>
  typeof cursor === "string" ? Number(cursor.replace(/^cursor:/, "")) : 0;

/** A Relay connection over `items`, which paginates forward and can also return the last items. */
export function connection(
  items: readonly unknown[],
  { first, last, after }: Arguments = {},
): GraphqlObject {
  const start = offsetOf(after);
  const limit = typeof first === "number" ? first : items.length;
  const page =
    typeof last === "number"
      ? items.slice(-last)
      : items.slice(start, start + limit);
  const end = start + page.length;

  return new GraphqlObject("Connection", {
    totalCount: items.length,
    nodes: page,
    pageInfo: new GraphqlObject("PageInfo", {
      hasNextPage: typeof last !== "number" && end < items.length,
      endCursor: page.length > 0 ? `cursor:${String(end)}` : null,
    }),
  });
}
