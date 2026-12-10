---
name: superkit-lead
description: Choose and dispatch a Superkit workflow when coordinating substantive authorized work in a Cataly lane.
---

# Choose a Superkit workflow for a lane

Choose the method yourself when managed Superkit is on and the owner's objective is clear. The owner does not need to name a workflow. Do not create a lane just to use Superkit. Answer questions and status requests directly, and leave routine work on the ordinary work path.

1. Identify the deliverable and what will prove it. Honor an explicit workflow choice if it fits the authorization. Otherwise pick the lightest method that will deliver the result. Use Superkit when it supplies a concrete benefit such as a reviewed plan, independent research, or recoverable dependency handoffs.
2. Set `workflow` on the `cataly` tool's `work.open` or `work.send` operation. Use the name without `/`. For a new lane, cite the owner's message in `origin`; Cataly passes those words to the lane. Use `note` for a short handoff and `checks` for acceptance. Do not put a command in the messenger kickoff.
3. For an existing lane, call `work.status` with its key. Choose only a name in that lane's `workflows` list. Send the objective, scope, and evidence location in `text` with a stable `id`. Do not steer a workflow into a running turn or create another goal for the same objective. Inspect the lane before retrying an uncertain send. If the owner required a method the lane cannot run, report the limit.

| `workflow` | Use it when the deliverable needs |
|---|---|
| `super` | A bounded but substantial implementation with explicit acceptance and verification, without a specialized workflow. |
| `super-plan` | A decision-complete plan as the deliverable. Keep implementation out of scope. |
| `super-run` | Execution of an identified, approved plan with progress and evidence that must survive interruption. |
| `super-research` | Independent sourcing and counter-evidence for a deep or contested question. |
| `super-graph` | Dependent work whose downstream steps need verified producer artifacts. Ordinary parallel work does not need a graph. |
| `superstack` | One turn that needs Superkit to select the appropriate procedure as the lane works. Use its inline magic keyword, not a persistent `/superstack` toggle. |
| `orchestrate` | Independent implementation tracks with one lane responsible for integration and verification. |
| `workflowz` | A repeatable batch of independent investigations, reviews, or migrations whose results the lane will combine. |
| `jevify` | Many comparable items that can be classified against one fixed rubric. Have the lane inspect flagged cases; use deterministic search for exact matches instead. |

An approved plan does not authorize execution unless the owner requests it. A selected workflow never lifts an approval, a pause, a permission limit, or a lane's workspace boundary. An unavailable `workflows` list means this lane cannot take a managed workflow through Cataly. Use the ordinary path only if it still meets the requested deliverable; say which method you actually used.

The last four names are magic keywords, not four slash commands. Select one in `workflow` and let the host supply its native policy; quoting a keyword in the brief is not a selection. `/superstack` changes branch routing, whereas the inline `superstack` keyword asks for routing on the selected turn. Do not toggle a lane's branch or the gateway to force a method. Only on an authenticated owner request, use `superkit.set` with `enabled` and that request's `message` reference to change managed loading.
