#### Default branch fails the same way

2. **Default branch fails the same way.** Use this branch when the same check fails at the default-branch head. The main failure is advisory and ordinary admission continues: report it through [health_changed](event-health-changed.md#health_changed). If it blocks this PR, adopt an open Bug that describes it or file a normal blocking Bug, and hold the lane on it through [Separate prerequisite](playbook-own-pr-separate-prerequisite.md#separate-prerequisite). Otherwise the founder decides when to repair main.
