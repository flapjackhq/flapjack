# Query Suggestions — delete completion

Route: `/query-suggestions`. Existing dashboard CRUD behavior is owned by
`engine/docs2/7_FRONT_END/DASHBOARD_MASTER_DESIGN.md`.

1. Create a uniquely named config through the visible form and see its card.
2. Wait for the initial build to finish, then choose Delete and accept confirmation.
3. See the exact `Config deleted` acknowledgement and the named card disappear.
4. Remain on the same rendered page without a document navigation or reload.

Browser owner: `tests/e2e-ui/full/query-suggestions.spec.ts`,
`delete confirms success without reloading the page`. No mocks or injected delays.
