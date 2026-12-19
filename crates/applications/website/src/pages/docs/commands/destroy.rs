use crate::components::CodeBlock;
use leptos::*;

#[component]
pub fn CommandDestroy() -> impl IntoView {
    view! {
        <div>
            <h1>"gfs destroy"</h1>
            <p class="lead">"Remove the database and the whole repository."</p>

            <h2>"Usage"</h2>
            <CodeBlock code="gfs destroy [--yes]"/>

            <h2>"Description"</h2>
            <p>"Removes the database container and the "<code>".gfs"</code>" directory, with every commit and branch. This cannot be undone."</p>
            <p>"GFS asks for confirmation first. "<code>"--yes"</code>" skips the question."</p>

            <h2>"See Also"</h2>
            <ul>
                <li><a href="/docs/commands/export">"gfs export"</a>" - Keep a copy of the data first"</li>
                <li><a href="/docs/commands/compute">"gfs compute stop"</a>" - Stop the database without removing anything"</li>
            </ul>
        </div>
    }
}
