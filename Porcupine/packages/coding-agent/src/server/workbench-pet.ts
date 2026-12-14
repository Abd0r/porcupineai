/**
 * Theme-synced pixel Porcupine companion perched on top of the composer box,
 * with a live pixel thought/action bubble driven by real session events.
 *
 * Pure CSS + inline crisp pixel SVG (zero rAF loops, zero layout thrash):
 * - idle: perched calmly with subtle eye blink & quill breath (bubble hidden)
 * - thinking: ponders with a "thinking..." thought bubble (and laptop ready)
 * - working: pulls out a tiny pixel laptop with glowing screen, types rapidly,
 *            and pops up the live action ("searching web...", "running cmd...", etc.)
 * - done: tucks laptop away, hops happily with a pixel spark + "done!" bubble
 * - offline: sleepy closed eyes + floating z
 *
 * Controlled by Settings -> Appearance -> "Porcupine companion" (default ON).
 */

export const WORKBENCH_PET_MARKUP = `<div class="composer-pet" id="composer-pet" data-state="idle" aria-hidden="true"><svg viewBox="0 0 28 13" width="84" height="39" shape-rendering="crispEdges"><g class="pet-body"><rect class="pet-coat" x="4" y="4" width="2" height="1"/><rect class="pet-coat" x="8" y="4" width="2" height="1"/><rect class="pet-coat" x="2" y="5" width="1" height="1"/><rect class="pet-quill-hi" x="4" y="5" width="2" height="1"/><rect class="pet-coat" x="6" y="5" width="2" height="1"/><rect class="pet-quill-hi" x="8" y="5" width="2" height="1"/><rect class="pet-coat" x="11" y="5" width="1" height="1"/><rect class="pet-coat" x="1" y="6" width="1" height="1"/><rect class="pet-quill-hi" x="2" y="6" width="2" height="1"/><rect class="pet-coat" x="4" y="6" width="5" height="1"/><rect class="pet-quill-hi" x="9" y="6" width="2" height="1"/><rect class="pet-coat" x="11" y="6" width="1" height="1"/><rect class="pet-coat" x="0" y="7" width="1" height="1"/><rect class="pet-quill-hi" x="1" y="7" width="1" height="1"/><rect class="pet-coat" x="2" y="7" width="9" height="1"/><rect class="pet-quill-hi" x="11" y="7" width="1" height="1"/><rect class="pet-coat" x="12" y="7" width="1" height="1"/><rect class="pet-coat" x="0" y="8" width="13" height="2"/><rect class="pet-quill-hi" x="12" y="9" width="1" height="1"/><rect class="pet-coat" x="1" y="10" width="9" height="1"/><rect class="pet-quill-hi" x="10" y="10" width="2" height="1"/><rect class="pet-coat" x="2" y="11" width="2" height="1"/><rect class="pet-coat" x="5" y="11" width="2" height="1"/><rect class="pet-coat" x="8" y="11" width="2" height="1"/><g class="pet-eyes"><rect class="pet-eye-w" x="4" y="7" width="1" height="1"/><rect class="pet-eye-w" x="8" y="7" width="1" height="1"/><rect class="pet-eye-w" x="3" y="8" width="1" height="1"/><rect class="pet-eye-k" x="4" y="8" width="1" height="1"/><rect class="pet-eye-w" x="8" y="8" width="1" height="1"/><rect class="pet-eye-k" x="9" y="8" width="1" height="1"/></g><g class="pet-eyes-sleep"><rect class="pet-eye-k" x="3" y="8" width="2" height="1"/><rect class="pet-eye-k" x="8" y="8" width="2" height="1"/></g><rect class="pet-foot" x="2" y="12" width="2" height="1"/><rect class="pet-foot" x="8" y="12" width="2" height="1"/><rect class="pet-paw pet-paw-l" x="13" y="10" width="2" height="1"/><rect class="pet-paw pet-paw-r" x="15" y="10" width="2" height="1"/></g><g class="pet-laptop"><rect class="pet-lap-case" x="14" y="12" width="10" height="1"/><rect class="pet-lap-key" x="15" y="11" width="2" height="1"/><rect class="pet-lap-key" x="18" y="11" width="2" height="1"/><rect class="pet-lap-lid" x="21" y="10" width="2" height="2"/><rect class="pet-lap-lid" x="22" y="7" width="2" height="4"/><rect class="pet-lap-lid" x="23" y="4" width="2" height="4"/><rect class="pet-lap-lid" x="24" y="3" width="2" height="2"/><rect class="pet-lap-screen" x="21" y="5" width="2" height="5"/><rect class="pet-lap-screen" x="22" y="4" width="2" height="4"/><rect class="pet-lap-code pet-lap-code-1" x="21" y="6" width="2" height="1"/><rect class="pet-lap-code pet-lap-code-2" x="22" y="8" width="2" height="1"/></g><g class="pet-spark"><rect class="pet-spark-dot" x="15" y="2" width="1" height="3"/><rect class="pet-spark-dot" x="14" y="3" width="3" height="1"/></g><g class="pet-zzz"><rect class="pet-zzz-dot" x="14" y="2" width="4" height="1"/><rect class="pet-zzz-dot" x="16" y="3" width="1" height="1"/><rect class="pet-zzz-dot" x="15" y="4" width="1" height="1"/><rect class="pet-zzz-dot" x="14" y="5" width="4" height="1"/></g></svg><span class="pet-bubble-wrap" id="pet-bubble-wrap" hidden><span class="pet-cloud-puffs"></span><span class="pet-bubble" id="pet-bubble"></span></span></div>`;

export const WORKBENCH_PET_STYLES = `
.composer-wrap { position: relative; margin-top: 32px; }
:root[data-show-pet="false"] .composer-wrap { margin-top: 0; }
.composer-pet { position: absolute; top: -39px; left: 16px; pointer-events: none; z-index: 2; line-height: 0; user-select: none; display: inline-flex; align-items: flex-end; gap: 8px; }
:root[data-show-pet="false"] .composer-pet { display: none; }
.pet-coat, .pet-quill { fill: var(--accent); }
.pet-quill-hi { fill: var(--warning, var(--reasoning, var(--accent))); }
.pet-foot, .pet-paw { fill: color-mix(in srgb, var(--accent) 68%, var(--bg)); }
.pet-eye-w { fill: #ffffff; }
.pet-eye-k { fill: var(--bg); }
.pet-lap-case, .pet-lap-lid { fill: var(--line); }
.pet-lap-key { fill: var(--muted); }
.pet-lap-screen { fill: color-mix(in srgb, var(--accent) 28%, var(--bg)); }
.pet-lap-code { fill: var(--accent); }
.pet-spark-dot { fill: var(--accent); }
.pet-zzz-dot { fill: var(--quiet); }

.pet-bubble-wrap { position: relative; display: inline-block; margin-bottom: 8px; }
.pet-bubble-wrap[hidden] { display: none; }
.pet-cloud-puffs { display: none; pointer-events: none; }
.composer-pet[data-state="thinking"] .pet-bubble-wrap { margin-bottom: 12px; margin-left: -22px; animation: pet-cloud-float 2.2s ease-in-out infinite; }
.composer-pet[data-state="done"] .pet-bubble-wrap { margin-left: -30px; }
.pet-bubble { position: relative; display: inline-block; padding: 4px 10px; border: var(--unit) solid var(--line); border-radius: var(--r1); background: var(--elevated, var(--surface)); color: var(--muted); font-size: 12px; line-height: 1.3; white-space: nowrap; max-width: 260px; overflow: visible; box-shadow: 0 2px 10px rgb(0 0 0 / 22%); animation: pet-bubble-in var(--motion-fast) var(--motion-ease) both; z-index: 1; }
.pet-bubble::before { content: ''; position: absolute; left: -5px; bottom: 6px; width: 6px; height: 6px; background: var(--elevated, var(--surface)); border-left: var(--unit) solid var(--line); border-bottom: var(--unit) solid var(--line); transform: rotate(45deg); }
.composer-pet[data-state="thinking"] .pet-bubble { border-color: var(--reasoning, var(--accent)); color: var(--reasoning, var(--accent)); border-radius: 999px; padding: 5px 14px; animation: none; }
.composer-pet[data-state="thinking"] .pet-cloud-puffs { display: block; position: absolute; inset: 0; z-index: 2; }
.composer-pet[data-state="thinking"] .pet-cloud-puffs::before { content: ''; position: absolute; left: 12px; top: -7px; width: 22px; height: 10px; border-radius: 12px 12px 0 0; background: var(--elevated, var(--surface)); border: var(--unit) solid var(--reasoning, var(--accent)); border-bottom: 0; }
.composer-pet[data-state="thinking"] .pet-cloud-puffs::after { content: ''; position: absolute; left: 32px; top: -10px; width: 28px; height: 13px; border-radius: 16px 16px 0 0; background: var(--elevated, var(--surface)); border: var(--unit) solid var(--reasoning, var(--accent)); border-bottom: 0; }
.composer-pet[data-state="thinking"] .pet-bubble::before { content: ''; position: absolute; left: -10px; bottom: -1px; width: 7px; height: 7px; border-radius: 50%; background: var(--elevated, var(--surface)); border: var(--unit) solid var(--reasoning, var(--accent)); transform: none; }
.composer-pet[data-state="thinking"] .pet-bubble::after { content: ''; position: absolute; left: -18px; bottom: -6px; width: 4px; height: 4px; border-radius: 50%; background: var(--elevated, var(--surface)); border: var(--unit) solid var(--reasoning, var(--accent)); }
:root[data-theme="pixel"] .composer-pet[data-state="thinking"] .pet-bubble { border-radius: 0; box-shadow: 2px 2px 0 var(--line-soft); padding: 5px 12px; }
:root[data-theme="pixel"] .composer-pet[data-state="thinking"] .pet-cloud-puffs::before { left: 10px; top: -6px; width: 20px; height: 8px; border-radius: 0; border-width: 2px; border-bottom: 0; }
:root[data-theme="pixel"] .composer-pet[data-state="thinking"] .pet-cloud-puffs::after { left: 28px; top: -9px; width: 28px; height: 11px; border-radius: 0; border-width: 2px; border-bottom: 0; }
:root[data-theme="pixel"] .composer-pet[data-state="thinking"] .pet-bubble::before { left: -10px; bottom: 0; width: 6px; height: 6px; border-radius: 0; background: var(--elevated, var(--surface)); border: 2px solid var(--reasoning, var(--accent)); }
:root[data-theme="pixel"] .composer-pet[data-state="thinking"] .pet-bubble::after { left: -18px; bottom: -5px; width: 4px; height: 4px; border-radius: 0; background: var(--reasoning, var(--accent)); border: 0; }
.composer-pet[data-state="working"] .pet-bubble { border-color: var(--accent); color: var(--text); }
.composer-pet[data-state="working"] .pet-bubble::before { border-left-color: var(--accent); border-bottom-color: var(--accent); }
.composer-pet[data-state="done"] .pet-bubble { border-color: var(--success, var(--accent)); color: var(--success, var(--accent)); }
.composer-pet[data-state="done"] .pet-bubble::before { border-left-color: var(--success, var(--accent)); border-bottom-color: var(--success, var(--accent)); }
:root[data-theme="pixel"] .pet-bubble { box-shadow: 2px 2px 0 var(--line-soft); border-radius: 0; }
:root[data-theme="pixel"] .composer-pet:not([data-state="thinking"]) .pet-bubble::before { transform: none; width: 4px; height: 4px; left: -6px; bottom: 6px; border: 0; background: var(--accent); }

.pet-body { transform-origin: 7px 13px; }
.pet-eyes { transform-origin: 6px 8px; }
.pet-eyes-sleep { opacity: 0; }
.pet-paw { opacity: 0; }
.pet-laptop { opacity: 0; transform: translateY(3px) scale(.85); transform-origin: 18px 13px; transition: opacity var(--motion-fast) var(--motion-ease), transform var(--motion-normal) var(--motion-ease); }
.pet-spark, .pet-zzz { opacity: 0; }

.composer-pet[data-state="idle"] .pet-body { animation: pet-breathe 3.6s ease-in-out infinite; }
.composer-pet[data-state="idle"] .pet-eyes { animation: pet-blink 4.4s step-end infinite; }

.composer-pet[data-state="thinking"] .pet-body { animation: pet-ponder 1.6s ease-in-out infinite; }
.composer-pet[data-state="thinking"] .pet-eyes { animation: pet-blink 3.2s step-end infinite; }

.composer-pet[data-state="working"] .pet-laptop { opacity: 1; transform: translateY(0) scale(1); }
.composer-pet[data-state="working"] .pet-paw { opacity: 1; }
.composer-pet[data-state="working"] .pet-body { animation: pet-focus 0.64s ease-in-out infinite; }
.composer-pet[data-state="working"] .pet-paw-l { animation: pet-type-l 0.28s steps(2,end) infinite; }
.composer-pet[data-state="working"] .pet-paw-r { animation: pet-type-r 0.28s steps(2,end) infinite; }
.composer-pet[data-state="working"] .pet-lap-code-1 { animation: pet-code-blink 0.56s steps(2,end) infinite; }
.composer-pet[data-state="working"] .pet-lap-code-2 { animation: pet-code-blink 0.56s steps(2,end) 0.28s infinite; }

.composer-pet[data-state="done"] .pet-body { animation: pet-celebrate 0.55s ease-out 2; }
.composer-pet[data-state="done"] .pet-spark { opacity: 1; animation: pet-spark-pop 0.9s ease-out 2; }

.composer-pet[data-state="offline"] .pet-eyes { opacity: 0; }
.composer-pet[data-state="offline"] .pet-eyes-sleep { opacity: 1; }
.composer-pet[data-state="offline"] .pet-zzz { opacity: 1; animation: pet-zzz-float 2.2s ease-in-out infinite; }

:root[data-theme="pixel"] .composer-pet * { animation-timing-function: steps(2,end) !important; }
:root[data-theme="cyberpunk"] .composer-pet[data-state="working"] :is(.pet-paw-l,.pet-paw-r) { animation-duration: 0.2s; }
:root[data-theme="tokyo-night"] .composer-pet[data-state="working"] :is(.pet-paw-l,.pet-paw-r) { animation-duration: 0.4s; }
:root[data-theme="static"] .composer-pet * { animation: none !important; transition: none !important; }
:root[data-reduced-motion="true"] .composer-pet * { animation: none !important; transition: none !important; }
@media (prefers-reduced-motion: reduce) { .composer-pet * { animation: none !important; transition: none !important; } }

@keyframes pet-bubble-in { from { opacity: 0; transform: translateY(3px); } to { opacity: 1; transform: translateY(0); } }
@keyframes pet-cloud-float { 0%,100% { transform: translateY(0); } 50% { transform: translateY(-2px); } }
@keyframes pet-breathe { 0%,100% { transform: translateY(0); } 50% { transform: translateY(-.5px); } }
@keyframes pet-ponder { 0%,100% { transform: translateY(0) rotate(0deg); } 50% { transform: translateY(-1px) rotate(-2deg); } }
@keyframes pet-blink { 0%,92%,100% { transform: scaleY(1); } 95%,97% { transform: scaleY(.1); } }
@keyframes pet-focus { 0%,100% { transform: translateY(0); } 50% { transform: translateY(.6px); } }
@keyframes pet-type-l { 0% { transform: translateY(0); } 50% { transform: translateY(1.2px); } }
@keyframes pet-type-r { 0% { transform: translateY(1.2px); } 50% { transform: translateY(0); } }
@keyframes pet-code-blink { 0% { opacity: .25; } 50% { opacity: 1; } }
@keyframes pet-celebrate { 0%,100% { transform: translateY(0); } 45% { transform: translateY(-3px); } }
@keyframes pet-spark-pop { 0% { opacity: 0; transform: translateY(2px); } 40% { opacity: 1; transform: translateY(-2px); } 100% { opacity: 0; transform: translateY(-4px); } }
@keyframes pet-zzz-float { 0%,100% { opacity: .25; transform: translate(0,1px); } 50% { opacity: .9; transform: translate(1.5px,-2px); } }
`;

export const WORKBENCH_PET_SCRIPT = `
let petDoneTimer=0;
function petLabelForTool(toolName){
  const n=String(toolName||'').toLowerCase();
  if(n.includes('web_search')||n==='x_search')return 'searching web…';
  if(n.includes('web_extract')||n.startsWith('browser_'))return 'browsing page…';
  if(n==='bash')return 'running cmd…';
  if(n==='read'||n==='ls'||n==='find'||n==='grep')return 'reading code…';
  if(n==='edit'||n==='write')return 'editing file…';
  if(n==='literature')return 'checking papers…';
  if(n==='experiments')return 'logging experiment…';
  if(n.includes('subagent'))return 'coordinating team…';
  if(n==='visualize'||n==='visualize_3d'||n==='show_markdown')return 'drawing visual…';
  if(n==='memory'||n==='session_search')return 'recalling notes…';
  if(n==='plan'||n==='tasks'||n==='goal')return 'updating plan…';
  return n?'using '+n.replace(/_/g,' ')+'…':'working…';
}
function updatePorcupinePet(state,message){
  const el=$('composer-pet'),wrap=$('pet-bubble-wrap'),bubble=$('pet-bubble');
  if(!el)return;
  if(petDoneTimer){clearTimeout(petDoneTimer);petDoneTimer=0;}
  el.dataset.state=state;
  if(bubble){
    const text=typeof message==='string'?message:(state==='thinking'?'thinking…':state==='working'?'working…':state==='done'?'done!':'');
    bubble.textContent=text;
    if(wrap)wrap.hidden=!text;
  }
  if(state==='done'){
    petDoneTimer=setTimeout(()=>{petDoneTimer=0;if(!streaming&&connected)updatePorcupinePet('idle','');},2200);
  }
}
`;
