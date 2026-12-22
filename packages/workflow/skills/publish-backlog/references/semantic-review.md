# Semantic review before publication

Read this after a structurally valid preview. The validator cannot determine whether the proposed product or its acceptance checks are correct.

- Trace each release requirement to at least one concrete `Done when` line, and verify the line tests the intended behavior.
- Confirm each uncovered specification ID is deliberately later, withdrawn, or still a gap. Review enabling-only work for a real release need.
- Check both directions of scope: no missing integration or human work, and no item that silently expands the first release.
- Check open questions and decision, human, hold, and date gates. A syntactically present gate may still block the wrong work.
- For every `Done when` line, name each state, output, or behavior it exercises or observes that the item itself does not build. Trace each one to the producing item through `blocked_by`, directly or transitively, before accepting an offline or live preview. A check of another item's saved behavior depends on that item even when test data could be seeded directly. Test credentials and other synthetic fixtures that the item can create need no edge to a separate provisioning item. A denial probe against the current item's own resource needs no edge to a later item merely because the probe uses a direct request; identify a specific later behavior the check consumes before adding an edge. If the item consumes another outcome, add the missing blocker. Otherwise move the check to the producing item or a later one. Keep the graph acyclic; shared code alone does not create a dependency. Record any unresolved trace finding as blocking. A valid preview is not an acceptable plan while such a finding is neither fixed nor recorded as open and blocking.
- Review native parent and blocker relations against the real dependency order. Verify existing issue references and overlap candidates with the target owner.
- Review the latest specification revision and affected decisions; a valid hash proves byte identity, not approval or relevance.

Check each question owner and source identity, and compare delegation bounds and Delegates: classes with the founder’s actual words. A grant reference is reviewable intent only. Reject product or preference calls hidden as needs: human; use founder-owned needs: decision questions. Human actions retain their human gate; questions on them also need identified decision headings. Publication cannot grant runtime authority or resolve consequential questions.
