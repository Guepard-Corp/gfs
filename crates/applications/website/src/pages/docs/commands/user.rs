use crate::components::CodeBlock;
use leptos::*;

#[component]
pub fn CommandUser() -> impl IntoView {
    view! {
        <div>
            <h1>"gfs user"</h1>
            <p class="lead">"Manage database users and their privileges."</p>

            <h2>"Usage"</h2>
            <CodeBlock code={"gfs user create <NAME> [--preset readonly|readwrite|admin] [--password <PASSWORD>]\ngfs user list\ngfs user set-password <NAME>\ngfs user apply-preset <NAME> <PRESET>\ngfs user grant <NAME> --privileges <LIST> <TARGET>\ngfs user revoke <NAME> --privileges <LIST> <TARGET>\ngfs user list-privs <NAME>\ngfs user drop <NAME>"}/>

            <h2>"Description"</h2>
            <p>"Without "<code>"--password"</code>", GFS generates a strong one and shows it once. Applying a lower preset removes the privileges the higher one gave."</p>
            <p>"The target of "<code>"grant"</code>" and "<code>"revoke"</code>" is one of "<code>"--on-database"</code>", "<code>"--on-schema"</code>", "<code>"--on-table"</code>", "<code>"--on-all-tables-in-schema"</code>", "<code>"--on-sequence"</code>", or "<code>"--on-all-sequences-in-schema"</code>"."</p>
            <p>"SQLite has no users: it is a file, not a server."</p>

            <h2>"Examples"</h2>
            <CodeBlock code={"gfs user create reporting --preset readonly\ngfs user grant reporting --privileges SELECT,INSERT --on-table public.reports"}/>

            <h2>"See Also"</h2>
            <ul>
                <li><a href="/docs/commands/status">"gfs status"</a>" - Connection information"</li>
                <li><a href="/docs/commands/query">"gfs query"</a>" - Query the database"</li>
            </ul>
        </div>
    }
}
