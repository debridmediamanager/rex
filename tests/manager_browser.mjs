// Node 22+, Chrome remote debugging, and a disposable manager with at least one server.
// REX_MANAGER_TOKEN=... node tests/manager_browser.mjs http://127.0.0.1:32300 http://127.0.0.1:9222
// Use loopback tunnels for remote hosts. Only this test's new tab is driven or closed.
import { once } from 'node:events';
import { setTimeout as sleep } from 'node:timers/promises';

const [manager, cdp] = process.argv.slice(2);
const token = process.env.REX_MANAGER_TOKEN;
if (!token || !manager || !cdp) throw Error('Provide REX_MANAGER_TOKEN, manager URL and CDP URL');
const tab = await (await fetch(cdp + '/json/new?about:blank', {method: 'PUT'})).json();
const socket = new WebSocket(tab.webSocketDebuggerUrl);
let id = 0;
async function send(method, params = {}) {
    socket.send(JSON.stringify({id: ++id, method, params}));
    for (;;) {
        const [event] = await once(socket, 'message', {signal: AbortSignal.timeout(15000)});
        const reply = JSON.parse(event.data);
        if (reply.id !== id) continue;
        if (reply.error) throw Error(reply.error.message);
        return reply.result;
    }
}
async function evaluate(expression) {
    const reply = await send('Runtime.evaluate', {expression, awaitPromise: true, returnByValue: true});
    if (reply.exceptionDetails) throw Error(reply.exceptionDetails.text);
    return reply.result.value;
}
function check(label, passed) {
    console.log(passed ? 'PASS' : 'FAIL', label);
    if (!passed) process.exitCode = 1;
}
try {
    await once(socket, 'open');
    await send('Page.navigate', {url: manager});
    for (let i = 0; i < 100 && !await evaluate('!!document.querySelector("#tok")'); i++) await sleep(100);
    if (await evaluate('location.origin') !== new URL(manager).origin) throw Error('Unexpected origin');
    await evaluate(`document.querySelector('#tok').value=${JSON.stringify(token)}; save(); void 0`);
    for (let i = 0; i < 100 && !await evaluate('!!document.querySelector("#rows button")'); i++) await sleep(100);
    if (!await evaluate('!!document.querySelector("#rows button")')) throw Error('Expected a server row');
    check('a successful refresh clears the previous authentication error', await evaluate(`(async () => {
        const original = sessionStorage.getItem('t');
        try {
            sessionStorage.removeItem('t');
            await load();
            if (!document.body.innerText.includes('unauthorized') && !document.querySelector('[role=alert]')?.textContent
                && !document.querySelector('#out').textContent) return false;
        } finally {
            sessionStorage.setItem('t', original);
        }
        await load();
        return !document.querySelector('#out').textContent && !document.querySelector('[role=alert]')?.textContent;
    })()`));
    for (const width of [375, 820, 1280]) {
        await send('Emulation.setDeviceMetricsOverride', {width, height: 800, deviceScaleFactor: 1, mobile: false});
        check('page and form fit at ' + width, await evaluate(`document.documentElement.scrollWidth <=
            document.documentElement.clientWidth && [...document.querySelectorAll('input,select,#f button')]
            .every(el => el.getBoundingClientRect().right <= document.documentElement.clientWidth)`));
    }
    check('refresh preserves focused action and updates changed status', await evaluate(`(async () => {
        const button = document.querySelector('#rows button'), status = button.closest('tr').cells[2];
        button.focus();
        status.textContent = 'stale';
        await load();
        return document.activeElement === button && status.textContent !== 'stale';
    })()`));
    check('every form control has a label', await evaluate(`[...document.querySelectorAll('select,input')]
        .every(el => el.labels.length || el.getAttribute('aria-label'))`));
} finally {
    socket.close();
    await fetch(cdp + '/json/close/' + tab.id);
}
