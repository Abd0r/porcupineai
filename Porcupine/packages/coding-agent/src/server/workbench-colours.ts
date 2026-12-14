/** Theme-owned colour roles. Keep colour on controls and small cues, leaving the transcript calm. */
export const WORKBENCH_COLOUR_STYLES = `
:root[data-theme="workbench"][data-colour-mode="dark"] {
  --bg: #141416; --sidebar: #18181b; --surface: #202024; --surface-hover: #28282e; --canvas: #161619;
  --text: #f4f4f5; --muted: #c8c8d0; --quiet: #a1a1aa; --accent: #ff975c; --accent-ink: #141416;
  --line: #34343c; --line-soft: #25252b; --elevated: #202024; --user-bg: #252120; --selected-bg: #2c2420; --selection-bg: #4a2d1c; --code-bg: #18181c;
  --success: #86efac; --warning: #fbbf24; --danger: #fca5a5; --reasoning: #f5a677;
  --activity-code: #ff975c; --activity-skill: #f5a677; --activity-web: #fbbf24; --activity-peer: #fdba74;
}
:root[data-theme="workbench"][data-colour-mode="light"] {
  --bg: #fafafa; --sidebar: #f4f4f5; --surface: #f1f1f3; --surface-hover: #e6e6ea; --canvas: #f8f8fa;
  --text: #18181b; --muted: #45454e; --quiet: #52525b; --accent: #9a3412; --accent-ink: #ffffff;
  --line: #d4d4d8; --line-soft: #e4e4e7; --elevated: #ffffff; --user-bg: #f7efe9; --selected-bg: #f3e4da; --selection-bg: #f2d2be; --code-bg: #f1f1f3;
  --success: #166534; --warning: #854d0e; --danger: #991b1b; --reasoning: #9a3412;
  --activity-code: #9a3412; --activity-skill: #ab4009; --activity-web: #ab400c; --activity-peer: #9a3412;
}
:root[data-theme="pixel"][data-colour-mode="dark"] {
  --bg: #141416; --sidebar: #18181b; --surface: #202025; --surface-hover: #292930; --canvas: #16161a;
  --text: #f4f4f5; --muted: #c8c8d0; --quiet: #a1a1aa; --accent: #ff975c; --accent-ink: #141416;
  --line: #52525b; --line-soft: #2e2e36; --elevated: #202025; --user-bg: #27211e; --selected-bg: #30241d; --selection-bg: #4a2d1c; --code-bg: #18181c;
  --success: #86efac; --warning: #fbbf24; --danger: #fca5a5; --reasoning: #f5a677;
  --activity-code: #ff975c; --activity-skill: #f5a677; --activity-web: #fbbf24; --activity-peer: #fdba74;
}
:root[data-theme="pixel"][data-colour-mode="light"] {
  --bg: #f7f3eb; --sidebar: #ede6d8; --surface: #fcfaf4; --surface-hover: #eee6d6; --canvas: #fcfaf4;
  --text: #1c1917; --muted: #44403c; --quiet: #57534e; --accent: #9a3412; --accent-ink: #ffffff;
  --line: #57534e; --line-soft: #c7bfb0; --elevated: #fcfaf4; --user-bg: #f4e8dc; --selected-bg: #eeddcc; --selection-bg: #e9c9b2; --code-bg: #efe8da;
  --success: #166534; --warning: #854d0e; --danger: #991b1b; --reasoning: #9a3412;
  --activity-code: #9a3412; --activity-skill: #ab4009; --activity-web: #ab400c; --activity-peer: #9a3412;
}
:root[data-theme="tokyo-night"][data-colour-mode="dark"] {
  --bg: #1a1b26; --sidebar: #16161f; --surface: #24283b; --surface-hover: #2b3047; --canvas: #1c2032;
  --text: #d2dcff; --muted: #b8c3e7; --quiet: #a6b1d4; --accent: #9dbbff; --accent-ink: #18213b;
  --line: #465273; --line-soft: #30364e; --elevated: #24283b; --user-bg: #252e48; --selected-bg: #2a3651; --selection-bg: #3b4e78; --code-bg: #1c2032;
  --success: #aed58e; --warning: #edcd93; --danger: #f5a3bc; --reasoning: #9dbbff;
  --activity-code: #92dac6; --activity-skill: #cbb4fc; --activity-web: #91d5f5; --activity-peer: #d7b5f6;
}
:root[data-theme="tokyo-night"][data-colour-mode="light"] {
  --bg: #edf0f7; --sidebar: #e1e6f1; --surface: #e7ecf6; --surface-hover: #d4deef; --canvas: #f3f5fb;
  --text: #303c59; --muted: #435474; --quiet: #4c5b78; --accent: #31548d; --accent-ink: #ffffff;
  --line: #a4b3cd; --line-soft: #cad3e5; --elevated: #f3f5fb; --user-bg: #dfe7f5; --selected-bg: #d6e1f4; --selection-bg: #bfcfeb; --code-bg: #e1e7f2;
  --success: #315d29; --warning: #71501d; --danger: #99364f; --reasoning: #31548d;
  --activity-code: #245d50; --activity-skill: #60438d; --activity-web: #255775; --activity-peer: #694582;
}
:root[data-theme="cyberpunk"][data-colour-mode="dark"] {
  --bg: #13101d; --sidebar: #191423; --surface: #251e35; --surface-hover: #30263f; --canvas: #1b1528;
  --text: #f4eaff; --muted: #d4c2e6; --quiet: #bba8d0; --accent: #87e4dc; --accent-ink: #102625;
  --line: #644c7d; --line-soft: #3b2d4b; --elevated: #251e35; --user-bg: #2d2340; --selected-bg: #243b40; --selection-bg: #345359; --code-bg: #1b1528;
  --success: #a7dfa1; --warning: #f2cb89; --danger: #ffabc4; --reasoning: #a9c4ff;
  --activity-code: #87e4dc; --activity-skill: #dbb6fa; --activity-web: #9ed8f5; --activity-peer: #f0b1dd;
}
:root[data-theme="cyberpunk"][data-colour-mode="light"] {
  --bg: #fcf7ff; --sidebar: #f1e9f7; --surface: #f5eefb; --surface-hover: #e7dced; --canvas: #fffaff;
  --text: #352340; --muted: #604570; --quiet: #674879; --accent: #176059; --accent-ink: #ffffff;
  --line: #bba1c8; --line-soft: #e1d3e9; --elevated: #fffaff; --user-bg: #eee2f6; --selected-bg: #d9e9e5; --selection-bg: #bddbd4; --code-bg: #eee5f5;
  --success: #315d2b; --warning: #77501e; --danger: #a02e55; --reasoning: #3e5598;
  --activity-code: #176059; --activity-skill: #75408c; --activity-web: #2a587d; --activity-peer: #8d386e;
}
:root[data-theme="static"][data-colour-mode="dark"] {
  --bg: #141414; --sidebar: #1b1b1b; --surface: #242424; --surface-hover: #2d2d2d; --canvas: #191919;
  --text: #f2f2f2; --muted: #cdcdcd; --quiet: #aeaeae; --accent: #ededed; --accent-ink: #171717;
  --line: #585858; --line-soft: #343434; --elevated: #242424; --user-bg: #292929; --selected-bg: #333333; --selection-bg: #4a4a4a; --code-bg: #191919;
  --success: #cccccc; --warning: #dddddd; --danger: #eeeeee; --reasoning: #d6d6d6;
  --activity-code: #cccccc; --activity-skill: #dddddd; --activity-web: #cccccc; --activity-peer: #dddddd;
}
:root[data-theme="static"][data-colour-mode="light"] {
  --bg: #fcfcfc; --sidebar: #f1f1f1; --surface: #f5f5f5; --surface-hover: #e6e6e6; --canvas: #f7f7f7;
  --text: #202020; --muted: #484848; --quiet: #595959; --accent: #292929; --accent-ink: #ffffff;
  --line: #9a9a9a; --line-soft: #d7d7d7; --elevated: #ffffff; --user-bg: #eeeeee; --selected-bg: #e3e3e3; --selection-bg: #c9c9c9; --code-bg: #eeeeee;
  --success: #484848; --warning: #393939; --danger: #292929; --reasoning: #484848;
  --activity-code: #484848; --activity-skill: #393939; --activity-web: #484848; --activity-peer: #393939;
}
/* Use solid, theme-owned surfaces so foreground contrast stays predictable. */
::selection { background: var(--selection-bg); color: var(--text); }
:root { accent-color: var(--accent); }
.composer-wrap { background: var(--surface); }
.message.user { background: var(--user-bg); }
.session.active, :root[data-theme="pixel"] .session.active { background: var(--selected-bg); color: var(--text); border-left-color: var(--accent); }
.model-row[aria-selected="true"],.settings-tab[aria-selected="true"],.rail-toggle[aria-expanded="true"] { background: var(--selected-bg); color: var(--text); }
.settings-dialog,.work-rail-overlay,.jump-latest,.command-menu { background: var(--elevated); }
.send,.allow { background: var(--accent); color: var(--accent-ink); }
.send:not(:disabled):hover,.allow:not(:disabled):hover { filter: brightness(1.08); }
.session:hover:not(.active),.model-row:hover:not([aria-selected="true"]) { background: var(--surface-hover); }
.settings-trigger:hover,.quiet-button:hover,.model-label:hover,.scene-controls button:hover,.starters button:hover { background: var(--surface-hover); color: var(--text); }
.composer-wrap:focus-within { border-color: var(--accent); box-shadow: 0 0 0 3px color-mix(in srgb,var(--accent) 12%,transparent); }
.rich a { color: var(--accent); text-decoration-color: color-mix(in srgb,var(--accent) 65%,transparent); }
.rich a:hover { text-decoration-color: var(--accent); }
.rich blockquote { border-left: 2px solid var(--accent); }
.rich code,.code-block { background: var(--code-bg); }
.code-block code { background: transparent; }
.code-banner { background: var(--surface); }
.interactive-visual input { accent-color: var(--accent); }
.interactive-visual label:has(input:checked),.adaptive-body button[aria-pressed="true"] { background: var(--selected-bg); border-color: var(--accent); }
.status:has([data-state="ready"])::before { background: var(--success); }
.status:has([data-state="offline"])::before { background: var(--warning); }
.todo-item[data-state="done"] .todo-symbol { color: var(--success); }
.todo-item[data-state="blocked"] .todo-symbol { color: var(--warning); }
.todo-item[data-state="failed"] .todo-symbol { color: var(--danger); }
svg[data-kind="reasoning"],:root[data-colour-mode="light"] svg[data-kind="reasoning"] { color: var(--reasoning); }
.glyph-star { fill: currentColor; filter: drop-shadow(0 0 1.5px var(--reasoning)); }
svg:is([data-kind="coding"],[data-kind="editing"],[data-kind="terminal"]) { color: var(--activity-code); }
svg:is([data-kind="skill"],[data-kind="reading"]) { color: var(--activity-skill); }
svg:is([data-kind="web"],[data-kind="searching"]) { color: var(--activity-web); }
svg:is([data-kind="delegation"],[data-kind="spawn"],[data-kind="sending"],[data-kind="receiving"]) { color: var(--activity-peer); }
svg:is([data-kind="tool"],[data-kind="planning"],[data-kind="writing"]) { color: var(--warning); }
svg[data-kind="report"] { color: var(--success); }
svg[data-kind="stopping"],.collaboration-card[data-state="failed"] svg,.tool-activity[data-state="failed"] svg { color: var(--danger); }
/* High-contrast mode owns its colours; retain state labels and icon shapes. */
@media (forced-colors: active) {
  .send,.allow { background: ButtonFace; color: ButtonText; border: 1px solid ButtonText; }
  svg[data-kind],:root[data-colour-mode="light"] svg[data-kind="reasoning"] { color: CanvasText; }
  .glyph-star { filter: none; }
  .composer-wrap:focus-within { border-color: Highlight; box-shadow: none; }
  .session.active,.model-row[aria-selected="true"],.settings-tab[aria-selected="true"] { outline: 1px solid Highlight; }
}
`;
