use crate::components::CodeBlock;
use leptos::*;

#[component]
pub fn CommandBranch() -> impl IntoView {
    view! {
        <div>
            <h1>"gfs branch"</h1>
            <p class="lead">"List, create, delete, and restore branches."</p>

            <h2>"Usage"</h2>
            <CodeBlock code={"# List branches\ngfs branch\n\n# Create a branch at HEAD, or at a given commit or branch\ngfs branch <NAME> [START_POINT]\n\n# Create a branch and switch to it\ngfs branch -c <NAME>\n\n# Delete a branch, list deleted branches, restore one\ngfs branch -d <NAME>\ngfs branch --deleted\ngfs branch --restore <NAME>"}/>

            <h2>"Description"</h2>
            <p>"A branch points to a commit and has its own workspace, so changes made on one branch never reach another. GFS has no merge: to keep the work of a branch, keep working on it, or export its data."</p>
            <p>"A deleted branch can be restored for 30 days. Only committed work comes back."</p>

            <h2>"See Also"</h2>
            <ul>
                <li><a href="/docs/commands/checkout">"gfs checkout"</a>" - Switch to a branch"</li>
                <li><a href="/docs/commands/log">"gfs log"</a>" - View commit history"</li>
            </ul>
        </div>
    }
}
