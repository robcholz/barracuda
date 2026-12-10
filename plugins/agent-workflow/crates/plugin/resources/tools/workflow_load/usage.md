Call `workflow_actions` first, then pass one complete Workflow as a JSON
document string in `workflow`:
`{"id":"<id>","match":{"event":"<event>","topic":"<optional>"},"steps":[...]}`.
A step is `{"call":"<action address>","arguments":{...}}`, `{"return":{}}`, or
`{"if":{"source":"<link>","equals":<value>},"then":[...],"else":[...]}`
(`not_equals` instead of `equals`). An array, a catalog, or more than one
document is rejected.
`workflow_load` validates every Action address, argument link, and adjacent
response/request schema before persisting the definition.
A `$previous.output.<field>` argument is valid when one of the previous
Action's response shapes, usually its success shape, has that field with the
same schema; if the Action returns another shape, such as an error, that
execution fails at the step that reads the field.
