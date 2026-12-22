import { defineConfig } from "oxlint";

const functions = [
  "function",
  "class",
  {
    selector:
      "VariableDeclaration[declarations.0.init.type=/^(ArrowFunctionExpression|FunctionExpression)$/], ExportNamedDeclaration[declaration.type=/^(FunctionDeclaration|ClassDeclaration)$/], ExportNamedDeclaration[declaration.declarations.0.init.type=/^(ArrowFunctionExpression|FunctionExpression)$/], ExportDefaultDeclaration[declaration.type=/^(FunctionDeclaration|ClassDeclaration|ArrowFunctionExpression|FunctionExpression)$/]",
  },
];
const tests = {
  selector: ["expression", "expression.argument"]
    .flatMap((expression) => [
      `ExpressionStatement[${expression}.callee.name=/^(test|it|describe|suite|before|after|beforeEach|afterEach)$/]`,
      `ExpressionStatement[${expression}.callee.property.name=/^(test|it|describe|before|after|beforeEach|afterEach)$/]`,
      `ExpressionStatement[${expression}.callee.object.name=/^(test|it|describe|suite)$/]`,
    ])
    .join(", "),
};

const typed = {
  "typescript/no-redundant-type-constituents": "warn",
  "typescript/no-useless-default-assignment": "warn",
  "typescript/no-implied-eval": "warn",
  "typescript/no-explicit-any": "warn",
  "typescript/no-non-null-assertion": "warn",
  "typescript/no-unsafe-type-assertion": "warn",
  "typescript/no-unsafe-assignment": "warn",
  "typescript/no-unsafe-member-access": "warn",
  "typescript/no-unsafe-argument": "warn",
  "typescript/no-unsafe-call": "warn",
  "typescript/no-unsafe-return": "warn",
  "typescript/no-unnecessary-condition": "warn",
  "typescript/no-unnecessary-type-assertion": "warn",
  "typescript/switch-exhaustiveness-check": "warn",
  "typescript/only-throw-error": "warn",
  "typescript/prefer-optional-chain": "warn",
  "typescript/prefer-nullish-coalescing": "warn",
  "typescript/require-await": "warn",
  "typescript/unbound-method": "warn",
  "typescript/restrict-template-expressions": "warn",
  "typescript/no-base-to-string": "warn",
  "typescript/await-thenable": "warn",
  "typescript/require-array-sort-compare": "warn",
  "typescript/no-misused-spread": "warn",
  "typescript/no-misused-promises": "warn",
  "typescript/no-meaningless-void-operator": "warn",
  "typescript/no-floating-promises": "error",
} as const;
const shape = {
  "eslint/complexity": ["warn", 10],
  "eslint/max-depth": ["warn", 3],
  "eslint/max-params": ["warn", 3],
  "eslint/max-nested-callbacks": ["warn", 3],
  "eslint/max-lines": [
    "warn",
    { max: 400, skipBlankLines: true, skipComments: true },
  ],
  "eslint/max-lines-per-function": [
    "warn",
    { max: 60, skipBlankLines: true, skipComments: true },
  ],
  "eslint/no-nested-ternary": "warn",
  "eslint/no-empty": "warn",
  "eslint/no-lonely-if": "warn",
  "eslint/no-throw-literal": "warn",
  "import/no-cycle": "warn",
  "import/no-duplicates": "warn",
  "unicorn/no-useless-undefined": "warn",
} as const;

export default defineConfig({
  plugins: ["typescript", "unicorn", "import", "oxc", "eslint"],
  jsPlugins: [
    "@stylistic/eslint-plugin",
    "./scripts/check-async-assertions.ts",
  ],
  categories: { correctness: "error" },
  rules: {
    ...typed,
    ...shape,
    "typescript/ban-ts-comment": "error",
    "eslint/no-useless-catch": "error",
    "foreman/await-assertions": "error",
    "@stylistic/padding-line-between-statements": [
      "error",
      { blankLine: "always", prev: "*", next: "return" },
      { blankLine: "always", prev: "*", next: functions },
      { blankLine: "always", prev: functions, next: "*" },
      { blankLine: "always", prev: "*", next: tests },
      { blankLine: "always", prev: tests, next: "*" },
    ],
  },
  overrides: [
    {
      files: ["**/*.mjs", "**/*.js", "**/*.cjs"],
      rules: Object.fromEntries(
        Object.keys(typed).map((rule) => [rule, "off" as const]),
      ),
    },
    {
      // node:test's test() returns a promise the runner awaits.
      files: ["test/**", "packages/*/tests/**"],
      rules: {
        "typescript/no-floating-promises": "off",
        "typescript/require-await": "off",
      },
    },
  ],
});
