---
name: edit-model-projects
description: Build, inspect, measure, and change Faktory CadQuery models in place; use for any new model, design change, source edit, dependency, hint, drawing, or instruction sheet.
---
# Edit Model Projects

Work inside Faktory. Do not write model files on the local machine, and do not run CadQuery locally. Faktory builds, draws, and measures every draft for you.

1. Read `faktory://models`, then the model's `/open` resource. It holds the generated `AGENTS.md`, the open draft, and each `requests` entry that a person wrote.
2. Call `draft.change` with one small step: files, edits, a short `note`, and the looks and measurements that prove the step. It returns the result or the failing project line.
3. Read each picture before the next step. Use `model.look` for other angles and cuts. Use `model.measure` for gaps, overlaps, and sizes. Do not guess a clearance from a picture.
4. After a failure, send the fix as another `draft.change`. The draft keeps every accepted change.
5. Call `draft.save` when the design is correct. It creates one revision and waits for the render.
6. Call `request.finish` with a short reply for each request that the save answers.

Write each `note` for the person who watches the work. Say what changed in the object, such as `Lid now clears the fan`.

Read [project tools and bounds](references/tools.md) for inputs, limits, [dimensioned drawings](references/tools.md#dimensioned-drawings), and [instruction sheets](references/tools.md#instruction-sheets).

Static skills are procedural guidance, not permission to mutate. Generated project `AGENTS.md` remains canonical for its revision, paths, and dependency locks. Set your own guidance with `hints`. Keep project source within authorized MCP.
