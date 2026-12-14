/**
 * Adapted semantic tokens and conversation layout patterns from DeepSeek Harness (MIT).
 * Source revision and required notice: docs/gui-third-party-notices.md.
 * Porcupine owns the session transport, security policy and declarative visual renderers.
 */
export const WORKBENCH_STYLES = `
/*
Adapted from DeepSeek Harness. MIT License. Copyright (c) 2026 DeepSeek.
Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:
The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.
THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
*/
:root {
  color-scheme: dark;
  --bg: #141416;
  --sidebar: #18181b;
  --surface: #202024;
  --surface-hover: #28282e;
  --user-bg: #252120;
  --selected-bg: #2c2420;
  --canvas: #161619;
  --line: rgb(255 255 255 / 11%);
  --line-soft: rgb(255 255 255 / 6%);
  --text: #f4f4f5;
  --muted: #c8c8d0;
  --quiet: #a1a1aa;
  --accent: #ff975c;
  --accent-ink: #141416;
  --danger: #fca5a5;
  --plot-text: #e4e4e7;
  --plot-label: #b4b4bd;
  --plot-grid: #2a2a30;
  --plot-axis: #71717a;
  --unit: 1px;
  --s1: 4px;
  --s2: 8px;
  --s3: 12px;
  --s4: 16px;
  --s5: 20px;
  --s6: 24px;
  --s7: 32px;
  --s8: 40px;
  --s9: 48px;
  --r1: 6px;
  --r2: 12px;
  --r3: 18px;
  --small: 12px;
  --body: 14px;
  --title: 16px;
  --hero: 28px;
  --sidebar-width: 244px;
  --reading-min: 680px;
  --reading-max: 920px;
  --reading-width: clamp(var(--reading-min),64cqw,var(--reading-max));
  --composer-extra: 32px;
  --figure-height: 340px;
  --motion-fast: 120ms;
  --motion-ease: cubic-bezier(.2,.7,.2,1);
  --font: "Inter", -apple-system, BlinkMacSystemFont, "Segoe UI", Helvetica, Arial, sans-serif;
  font: var(--body)/1.6 var(--font);
  -webkit-font-smoothing: antialiased;
  -moz-osx-font-smoothing: grayscale;
}
* { box-sizing: border-box; }
[hidden] { display: none !important; }
body { margin: 0; height: 100dvh; background: var(--bg); color: var(--text); }
button, input, textarea { font: inherit; }
button { cursor: pointer; transition: background-color 120ms ease, border-color 120ms ease, color 120ms ease, opacity 120ms ease; }
button:focus-visible, summary:focus-visible, canvas:focus-visible, input:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
.shell { height: 100%; display: grid; grid-template-columns: var(--sidebar-width) minmax(0,1fr); grid-template-rows: minmax(0,1fr); }
.sidebar { background: var(--sidebar); border-right: var(--unit) solid var(--line-soft); padding: var(--s5) var(--s3) var(--s4); display: flex; flex-direction: column; gap: var(--s5); min-height: 0; }
.brand { display: flex; align-items: center; justify-content: space-between; padding: 0 var(--s2); font-size: var(--title); font-weight: 600; letter-spacing: -.03em; color: var(--accent); }
.edition { font-size: var(--small); color: var(--quiet); font-weight: 400; letter-spacing: 0; }
.caption { margin: 0 var(--s2) var(--s2); color: var(--quiet); font-size: 11px; font-weight: 600; letter-spacing: .06em; text-transform: uppercase; }
.sessions { display: grid; gap: 2px; overflow: auto; }
.session { min-width: 0; border: 0; border-left: 2px solid transparent; border-radius: var(--r1); background: transparent; color: var(--muted); text-align: left; padding: 7px 10px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
.session:hover { background: var(--surface-hover); color: var(--text); }
.session.active { background: var(--selected-bg, var(--surface-hover)); border-left-color: var(--accent); color: var(--text); font-weight: 500; }
.new-session { color: var(--text); background: var(--surface); border: var(--unit) solid var(--line); border-radius: var(--r2); padding: 8px var(--s3); text-align: left; font-weight: 500; }
.new-session:hover { background: var(--surface-hover); border-color: var(--accent); }
.side-foot { margin-top: auto; padding: var(--s2); color: var(--quiet); font-size: var(--small); }
.main { min-width: 0; min-height: 0; display: flex; flex-direction: column; height: 100%; container-type: inline-size; }
.topbar { min-height: var(--s9); flex-shrink: 0; border-bottom: var(--unit) solid var(--line-soft); background: var(--bg); display: flex; align-items: center; justify-content: space-between; padding: 0 var(--s6); gap: var(--s4); }
.topbar strong { font-size: var(--small); font-weight: 600; color: var(--text); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.status { font-size: var(--small); color: var(--quiet); display: flex; align-items: center; gap: var(--s2); white-space: nowrap; }
.dot { width: 6px; height: 6px; background: var(--quiet); border-radius: 50%; }
.dot.busy { background: var(--accent); box-shadow: 0 0 8px var(--accent); }
.content { width: min(calc(var(--reading-width) + var(--composer-extra) + var(--s7) * 2),100%); margin: 0 auto; padding: var(--s6) var(--s7) var(--s4); display: flex; flex-direction: column; flex: 1; min-height: 0; }
.welcome { margin: auto; padding: var(--s8) 0; }
.welcome h1 { font-size: var(--hero); font-weight: 600; letter-spacing: -.035em; margin: 0 0 var(--s2); }
.welcome p { color: var(--muted); margin: 0; }
.feed { overflow: auto; flex: 1; min-height: 0; display: flex; flex-direction: column; gap: var(--s6); padding: var(--s4) var(--s4) var(--s7); scrollbar-gutter: stable both-edges; scrollbar-width: thin; scrollbar-color: var(--line) transparent; }
.feed > * { flex-shrink: 0; contain: layout style; }
.message { white-space: pre-wrap; overflow-wrap: anywhere; max-width: 100%; content-visibility: auto; contain-intrinsic-size: auto 96px; }
.tool-activity, .thinking, .permission, .collaboration-card { content-visibility: auto; contain-intrinsic-size: auto 48px; }
.message.user { align-self: flex-end; max-width: 82%; background: var(--user-bg, var(--surface)); border: var(--unit) solid var(--line-soft); padding: 10px var(--s4); border-radius: var(--r2); }
.message.assistant { align-self: stretch; }
.message.tool { color: var(--quiet); font-size: var(--small); padding: 0; }
.label { color: var(--muted); font-size: var(--small); margin-bottom: var(--s2); }
.message.user .label, .message.tool .label { display: none; }
.composer-wrap { flex-shrink: 0; border: var(--unit) solid var(--line); background: var(--surface); border-radius: var(--r3); padding: var(--s3) var(--s4); box-shadow: 0 4px 16px rgb(0 0 0 / 20%); transition: border-color 120ms ease; }
.composer-wrap:focus-within { border-color: var(--accent); }
.composer { display: block; width: 100%; resize: vertical; min-height: var(--s9); max-height: 25dvh; background: transparent; border: 0; color: var(--text); outline: none; padding: var(--s1); }
.composer::placeholder { color: var(--quiet); }
.compose-row { display: flex; justify-content: space-between; align-items: center; gap: var(--s2); padding-top: var(--s2); }
.hint { font-size: var(--small); color: var(--quiet); }
.actions { display: flex; gap: var(--s2); }
.send, .allow { background: var(--accent); color: var(--accent-ink); border: 0; border-radius: var(--r1); padding: 6px var(--s4); font-size: var(--small); font-weight: 600; }
.send:hover:not(:disabled), .allow:hover { filter: brightness(1.08); }
.send:disabled { background: var(--surface-hover); color: var(--quiet); border: var(--unit) solid var(--line); opacity: 1; cursor: not-allowed; }
.stop, .deny { border: var(--unit) solid var(--line); background: transparent; color: var(--muted); border-radius: var(--r1); padding: 6px var(--s3); font-size: var(--small); }
.stop:hover, .deny:hover { color: var(--text); border-color: var(--quiet); }
.permission { border-left: 3px solid var(--accent); border-radius: var(--r1); padding: var(--s4); background: var(--surface); }
.permission p { color: var(--muted); margin: var(--s2) 0 var(--s4); white-space: pre-wrap; }
.error { flex-shrink: 0; color: var(--danger); font-size: var(--small); padding: var(--s2) 0; }
.notice { flex-shrink: 0; font-size: var(--small); color: var(--quiet); margin-top: var(--s2); }
.auth { position: fixed; inset: 0; background: var(--bg); display: grid; place-items: center; padding: var(--s6); }
.auth-card { width: min(420px,100%); }
.auth-card h2 { font-size: var(--hero); font-weight: 500; letter-spacing: -.03em; margin: 0 0 var(--s3); }
.auth-card p { color: var(--muted); margin-bottom: var(--s6); }
.auth-card label { font-size: var(--small); color: var(--muted); }
.auth-card input { width: 100%; padding: var(--s3); border: var(--unit) solid var(--line); border-radius: var(--r1); background: var(--surface); color: var(--text); margin: var(--s2) 0 var(--s4); }
.auth-card button { float: right; padding: var(--s2) var(--s4); }
.visualization-card { width: 100%; align-self: stretch; background: color-mix(in srgb, var(--surface) 74%, var(--bg)); border: var(--unit) solid var(--line-soft); border-radius: var(--r2); padding: var(--s4) var(--s5); overflow-wrap: anywhere; display: flex; flex-direction: column; gap: var(--s3); }
.visualization-card h2 { font-size: var(--title); font-weight: 600; letter-spacing: -.02em; margin: 0; color: var(--text); }
.visualization-card p { color: var(--muted); font-size: var(--small); margin: var(--s1) 0 var(--s2); }
.visual-description { color: var(--muted); font-size: var(--small); }
.visual-description > :first-child { margin-top: 0; }
.visual-description > :last-child { margin-bottom: 0; }
.scene-canvas { display: block; width: 100%; height: clamp(220px,34vw,var(--figure-height)); border: var(--unit) solid var(--line-soft); border-radius: var(--r1); background: var(--canvas); touch-action: none; }
.scene-controls { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s2) var(--s3); }
.scene-controls:empty { display: none; }
.scene-controls label { display: inline-flex; align-items: center; gap: var(--s2); font-size: var(--small); color: var(--muted); }
.scene-controls button, .adaptive-body button { color: var(--text); background: var(--bg); border: var(--unit) solid var(--line); border-radius: var(--r1); padding: 5px var(--s3); font-size: var(--small); font-weight: 500; }
.scene-controls button:hover, .adaptive-body button:hover { background: var(--surface-hover); border-color: var(--accent); }
.adaptive-body { display: flex; flex-direction: column; gap: var(--s3); }
.adaptive-body form { display: grid; gap: var(--s3); }
.adaptive-body form label { display: flex; flex-direction: column; gap: 6px; font-size: var(--small); color: var(--muted); }
.adaptive-pills { display: flex; flex-wrap: wrap; gap: var(--s2); }
.adaptive-detail { display: flex; flex-direction: column; gap: var(--s2); padding-top: var(--s2); border-top: var(--unit) solid var(--line-soft); }
.adaptive-progress { height: 6px; width: 100%; background: var(--bg); border: var(--unit) solid var(--line-soft); border-radius: var(--r1); overflow: hidden; }
.adaptive-progress > span { display: block; height: 100%; background: var(--accent); transition: width var(--motion-fast) var(--motion-ease); }
.adaptive-step-head, .adaptive-item-head { display: flex; align-items: baseline; justify-content: space-between; gap: var(--s3); font-size: var(--small); }
.adaptive-step-head span, .adaptive-item-head span { color: var(--accent); font-variant-numeric: tabular-nums; font-weight: 600; }
.adaptive-item, .adaptive-flashcard { display: flex; flex-direction: column; gap: var(--s2); padding: var(--s3); background: var(--bg); border: var(--unit) solid var(--line-soft); border-radius: var(--r1); }
.adaptive-meta { margin: 0 !important; color: var(--quiet); font-size: 11px; }
.adaptive-footer { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s3); }
.adaptive-footer:has(> .adaptive-status:only-child:empty) { display: none; }
.adaptive-status { margin: 0 !important; color: var(--quiet); font-size: var(--small); font-variant-numeric: tabular-nums; }
.adaptive-status:empty { display: none; }
.adaptive-body button[aria-pressed="true"] { background: var(--selected-bg); border-color: var(--accent); color: var(--accent); }
.interactive-visual :is(input[type="range"],input[type="checkbox"],input[type="radio"]) { accent-color: var(--accent); }
.interactive-visual :is(input:not([type="range"]):not([type="checkbox"]):not([type="radio"]),select,textarea) { background: var(--bg); color: var(--text); border: var(--unit) solid var(--line); border-radius: var(--r1); padding: 6px var(--s2); font-size: var(--small); }
.interactive-visual :is(input,select,textarea):focus { outline: none; border-color: var(--accent); }
.adaptive-send, .interactive-visual > button:not(.stop):not(.quiet-button) { background: var(--accent); color: var(--accent-ink); border: 0; border-radius: var(--r1); padding: 6px var(--s4); font-size: var(--small); font-weight: 600; }
.adaptive-send:hover:not(:disabled), .interactive-visual > button:not(.stop):not(.quiet-button):hover:not(:disabled) { filter: brightness(1.08); }
.adaptive-send:disabled, .interactive-visual > button:disabled { background: var(--surface-hover); color: var(--quiet); border: var(--unit) solid var(--line); opacity: 1; cursor: not-allowed; }
.adaptive-body details { border: var(--unit) solid var(--line-soft); border-radius: var(--r1); padding: var(--s2) var(--s3); background: var(--bg); margin-bottom: var(--s2); }
.adaptive-body summary { cursor: pointer; font-weight: 500; color: var(--text); }
.visualization-hint { color: var(--quiet); font-size: var(--small); margin-top: var(--s1); }
.scene-contents { overflow: auto; max-width: 100%; max-height: var(--figure-height); color: var(--muted); font-size: var(--small); margin: var(--s3) 0; }
.scene-contents summary { cursor: pointer; }
.scene-contents ul { padding-left: var(--s5); }
.scene-contents table { border-collapse: collapse; min-width: 100%; white-space: nowrap; font-variant-numeric: tabular-nums; }
.scene-contents th, .scene-contents td { padding: var(--s2) var(--s3); text-align: left; border-bottom: var(--unit) solid var(--line-soft); font-weight: 400; }
.scene-contents th { color: var(--text); }
.scene-contents caption { text-align: left; white-space: normal; padding: var(--s3) 0; color: var(--quiet); }
.chart-legend { display: flex; flex-wrap: wrap; gap: var(--s2) var(--s5); padding: 0; list-style: none; color: var(--muted); font-size: var(--small); margin: var(--s2) 0; }
@media (max-width: 700px) {
  .shell { grid-template-columns: minmax(0,1fr); }
  .sidebar { display: none; }
  .topbar { padding: 0 var(--s4); }
  .content { padding: var(--s4) var(--s4) var(--s3); }
  .feed { gap: var(--s6); }
  .hint { max-width: 60%; }
}
`;
