use crate::components::CodeBlock;
use leptos::*;

#[component]
pub fn CommandFsck() -> impl IntoView {
    view! {
        <div>
            <h1>"gfs fsck"</h1>
            <p class="lead">"Check the integrity of a repository. It removes nothing."</p>

            <h2>"Usage"</h2>
            <CodeBlock code="gfs fsck [--json] [--grace <SECONDS>]"/>

            <h2>"Description"</h2>
            <p>"Walks from every branch and HEAD, and reports what cannot be reached, what is referenced but missing, and entries it cannot identify."</p>

            <h2>"Exit Codes"</h2>
            <ul>
                <li><code>"0"</code>" - Consistent, nothing to collect"</li>
                <li><code>"1"</code>" - Unreachable objects found"</li>
                <li><code>"2"</code>" - Corruption found"</li>
                <li><code>"3"</code>" - The check could not be completed, so it says nothing about the repository"</li>
            </ul>

            <h2>"Options"</h2>
            <ul>
                <li><code>"--grace"</code>" - Seconds an entry must have existed before it counts as garbage (default: 86400, one day)"</li>
                <li><code>"--json"</code>" - Machine-readable output"</li>
                <li><code>"--path"</code>" - Path to the GFS repository root (default: current directory)"</li>
            </ul>
        </div>
    }
}
