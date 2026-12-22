type AssertionCall = {
  callee: { property: { name: string } };
};
type RuleContext = {
  report: (finding: { node: AssertionCall; messageId: string }) => void;
};

export default {
  meta: { name: "foreman" },
  rules: {
    "await-assertions": {
      meta: {
        type: "problem",
        schema: [],
        messages: {
          floating:
            "Await or return assert.rejects/doesNotReject, or store its promise for later consumption.",
        },
      },
      create(context: RuleContext) {
        return {
          'ExpressionStatement > CallExpression[callee.object.name="assert"][callee.property.name=/^(rejects|doesNotReject)$/]'(
            node: AssertionCall,
          ) {
            context.report({ node, messageId: "floating" });
          },
        };
      },
    },
  },
};
