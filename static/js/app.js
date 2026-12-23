// Global state
let config = {
    mqtt_servers: {},
    mqtt_monitors: {},
    alpaca_monitors: {},
    home_assistant_monitors: {},
    monitor_groups: {},
    switches: {},
    switch_device: {
        enabled: true,
        name: null,
        description: null,
        auto_connect: true
    },
    server_port: 8080,
    device_name: "LLAMA Safety Monitor",
    location: "",
    logging_enabled: false
};

let loggingStatus = {
    enabled: false,
    current_file: "",
    files: []
};

let currentEditId = null;
let currentEditType = null;

// HTML escape function to prevent XSS
function escapeHtml(text) {
    if (!text) return '';
    const div = document.createElement('div');
    div.textContent = text;
    return div.innerHTML;
}

// ---------------------------------------------------------------------------
// Shared render helpers (status dots, labels, times). Colour meanings follow
// the observatory UI style guide: green OK, red bad (blink: needs attention
// now), orange pending, blue informational, grey unknown / never seen / off.
// ---------------------------------------------------------------------------

function dot(color, blink = false) {
    return `<span class="status-indicator ${color}${blink ? ' blink' : ''}"></span>`;
}

// Dot + label, e.g. stateHtml('green', 'Safe')
function stateHtml(color, label, blink = false) {
    return `${dot(color, blink)}${label}`;
}

function safeHtml(isSafe) {
    return isSafe ? stateHtml('green', 'Safe') : stateHtml('red', 'UNSAFE');
}

// "Never" / "12s ago" / "3m ago" / "2h ago" / "4d ago"
function agoText(timestamp) {
    if (!timestamp) return 'Never';
    const s = Math.max(0, Math.round((Date.now() - new Date(timestamp).getTime()) / 1000));
    if (s < 60) return `${s}s ago`;
    if (s < 3600) return `${Math.floor(s / 60)}m ago`;
    if (s < 86400) return `${Math.floor(s / 3600)}h ago`;
    return `${Math.floor(s / 86400)}d ago`;
}

function agoHtml(timestamp) {
    if (!timestamp) return 'Never';
    return `<span title="${new Date(timestamp).toLocaleString()}">${agoText(timestamp)}</span>`;
}

function emptyHtml(text) {
    return `<p class="empty">${text}</p>`;
}

// A compact on/off toggle for table cells (no state word: the column header names it)
function miniToggle(checked, onchange, title) {
    return `<label class="switch-label" title="${title}">` +
        `<input type="checkbox" ${checked ? 'checked' : ''} onchange="${onchange}">` +
        `<span class="slider"></span></label>`;
}

function enabledHtml(enabled) {
    return enabled ? 'Enabled' : stateHtml('gray', 'Disabled');
}

// Seconds left in a pending (hold time) change
function pendingRemaining(pendingSince, holdSeconds) {
    const elapsed = Math.floor((Date.now() - new Date(pendingSince).getTime()) / 1000);
    return Math.max(0, holdSeconds - elapsed);
}

// Per monitor type (MonitorStatus.monitor_type): its label, config section and API path
function monitorKind(monitorType) {
    if (monitorType === 'MQTT') return { label: 'MQTT', section: 'mqtt_monitors', path: 'mqtt' };
    if (monitorType === 'Home Assistant') return { label: 'Home Assistant', section: 'home_assistant_monitors', path: 'homeassistant' };
    // Weather thresholds carry their own condition (see monitorConditionHtml), so they have no section
    if (monitorType === 'WEATHER') return { label: 'Weather', path: 'weather' };
    return { label: 'Alpaca', section: 'alpaca_monitors', path: 'alpaca' };
}

// The status cell of a safety monitor
function monitorStateHtml(m) {
    if (!m.enabled) return stateHtml('gray', 'Disabled');
    if (!m.last_update && m.current_value == null) return stateHtml('gray', 'Not seen');
    const current = m.is_safe ? 'Safe' : 'UNSAFE';
    if (m.pending_is_safe != null && m.pending_since) {
        const next = m.pending_is_safe ? 'Safe' : 'UNSAFE';
        return stateHtml('orange', `${current} &rarr; ${next}`) +
            `<span class="sub">in ${pendingRemaining(m.pending_since, m.hold_time_seconds)}s</span>`;
    }
    if (m.error) return stateHtml('red', 'UNSAFE', true);
    return safeHtml(m.is_safe);
}

// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Pages and sub-tabs. The URL hash holds the open sub-tab; each page remembers
// its last sub-tab in this browser.
// ---------------------------------------------------------------------------

const PAGES = {
    status: ['status'],
    sources: ['mqtt', 'alpaca', 'homeassistant', 'weather-devices'],
    settings: ['general', 'monitor-groups', 'switches', 'broadcast']
};
// Tab names from before the Data Sources / Settings pages, so old links still work
const TAB_ALIASES = {
    'mqtt-servers': 'mqtt', 'mqtt-monitors': 'mqtt', 'alpaca-monitors': 'alpaca', 'discovery': 'alpaca'
};
const PAGE_KEY = 'llamawatch.page';

// Called after a sub-tab is shown, e.g. tabShownHooks['weather-devices'] = loadWeatherDevices
const tabShownHooks = {};

function pageOfTab(tab) {
    return Object.keys(PAGES).find(page => PAGES[page].includes(tab));
}

function lastTabOf(page) {
    let tab = null;
    try { tab = localStorage.getItem(`llamawatch.tab.${page}`); } catch (e) { /* storage blocked */ }
    return PAGES[page].includes(tab) ? tab : PAGES[page][0];
}

function currentTab() {
    const active = document.querySelector('.page-content.active .tab-content.active');
    return active ? active.id.substring(4) : null;
}

// Show a page ('sources') or a sub-tab ('weather-devices'). Asks first if the tab
// being left has unsaved edits; resolves false if the user stays.
async function switchTab(name) {
    name = TAB_ALIASES[name] || name;
    const page = PAGES[name] ? name : pageOfTab(name);
    if (!page) return false;
    const tab = PAGES[name] ? lastTabOf(name) : name;

    const leaving = currentTab();
    if (leaving && leaving !== tab && !(await guardNavigation(leaving))) return false;

    document.querySelectorAll('#page-nav button[data-page]').forEach(button => {
        button.classList.toggle('act', button.dataset.page === page);
    });
    document.querySelectorAll('.page-content').forEach(content => {
        content.classList.toggle('active', content.id === `page-${page}`);
    });
    const pageEl = document.getElementById(`page-${page}`);
    pageEl.querySelectorAll('.tabs button[data-tab]').forEach(button => {
        button.classList.toggle('active', button.dataset.tab === tab);
    });
    pageEl.querySelectorAll('.tab-content').forEach(content => {
        content.classList.toggle('active', content.id === `tab-${tab}`);
    });

    // Remember (URL hash + this browser) without triggering navigation
    try {
        localStorage.setItem(PAGE_KEY, page);
        localStorage.setItem(`llamawatch.tab.${page}`, tab);
    } catch (e) { /* storage blocked */ }
    if (window.location.hash !== `#${tab}`) history.replaceState(null, '', `#${tab}`);

    if (tabShownHooks[tab]) tabShownHooks[tab]();
    return true;
}

// ---------------------------------------------------------------------------
// Unsaved changes. Edit forms (shown while adding or editing something) and the
// always-open settings cards record edits; leaving their tab asks to save or
// discard, and an untouched edit form is simply closed.
// ---------------------------------------------------------------------------

const FORMS = {
    'mqtt-server-form': { name: 'the MQTT server', popup: true, save: () => saveMqttServer(), discard: () => cancelMqttServer() },
    'mqtt-monitor-form': { name: 'the MQTT monitor', popup: true, save: () => saveMqttMonitor(), discard: () => cancelMqttMonitor() },
    'alpaca-monitor-form': { name: 'the Alpaca monitor', popup: true, save: () => saveAlpacaMonitor(), discard: () => cancelAlpacaMonitor() },
    'ha-monitor-form': { name: 'the Home Assistant monitor', popup: true, save: () => saveHaMonitor(), discard: () => cancelHaMonitor() },
    'ha-connection': { name: 'the Home Assistant connection', save: () => saveHaConnection(), discard: () => renderHaConnection() },
    'monitor-group-form': { name: 'the safety group', popup: true, save: () => saveMonitorGroup(), discard: () => cancelMonitorGroup() },
    'switch-form': { name: 'the switch', popup: true, save: () => saveSwitch(), discard: () => cancelSwitch() },
    'weather-device-form': { name: 'the weather device', popup: true, save: () => saveWeatherDevice(), discard: () => cancelWeatherDevice() },
    'settings-general': { name: 'General Settings', save: () => saveSettings(), discard: () => renderSettings() },
    'settings-switch-device': { name: 'ASCOM Switch Device', save: () => saveSwitchDeviceSettings(), discard: () => renderSwitchDeviceSettings() },
    'settings-broadcast': { name: 'Safety Broadcast', save: () => saveSafetyBroadcastSettings(), discard: () => renderSafetyBroadcastSettings() }
};
// A form is changed when its values differ from what they were when the user first
// touched it (so typing and undoing, or autofill, doesn't count), or when code marks
// it changed for edits that aren't form fields (e.g. reordering source chips).
const formBaselines = {};
const forcedDirty = new Set();

function formValues(id) {
    const el = document.getElementById(id);
    if (!el) return '';
    return JSON.stringify(Array.from(el.querySelectorAll('input, select, textarea'), f =>
        (f.type === 'checkbox' || f.type === 'radio') ? f.checked : f.value));
}

function isFormDirty(id) {
    if (forcedDirty.has(id)) return true;
    return formBaselines[id] !== undefined && formValues(id) !== formBaselines[id];
}

function anyFormDirty() {
    return Object.keys(FORMS).some(isFormDirty);
}

function markFormDirty(id) { forcedDirty.add(id); }
function markFormClean(id) {
    forcedDirty.delete(id);
    delete formBaselines[id];
}

// Record a form's values just before the user first interacts with it
const FORM_SELECTOR = Object.keys(FORMS).map(id => `#${id}`).join(',');
['pointerdown', 'focusin', 'keydown'].forEach(type => document.addEventListener(type, event => {
    const form = event.target.closest && event.target.closest(FORM_SELECTOR);
    if (form && formBaselines[form.id] === undefined) formBaselines[form.id] = formValues(form.id);
}, true));

window.addEventListener('beforeunload', event => {
    if (anyFormDirty()) {
        event.preventDefault();
        event.returnValue = '';
    }
});

function isShown(el) {
    return el.style.display !== 'none';
}

// Open an edit form (fresh: no unsaved changes) and bring it into view
function showForm(id) {
    const el = document.getElementById(id);
    if (isFormDirty(id) && isShown(el) &&
        !confirm(`Discard your unsaved changes to ${FORMS[id].name}?`)) {
        return false;
    }
    el.style.display = 'block';
    markFormClean(id);
    el.scrollIntoView({ behavior: 'smooth', block: 'start' });
    return true;
}

function hideForm(id) {
    document.getElementById(id).style.display = 'none';
    markFormClean(id);
}

// Resolves 'save', 'discard' or 'stay'
function askUnsaved(names) {
    const dialog = document.getElementById('unsaved-dialog');
    document.getElementById('unsaved-dialog-text').textContent =
        `You have unsaved changes to ${names.join(' and ')}.`;
    return new Promise(resolve => {
        const done = choice => {
            dialog.querySelectorAll('button[data-choice]').forEach(b => { b.onclick = null; });
            dialog.oncancel = null;
            if (dialog.open) dialog.close();
            resolve(choice);
        };
        dialog.querySelectorAll('button[data-choice]').forEach(b => { b.onclick = () => done(b.dataset.choice); });
        dialog.oncancel = event => { event.preventDefault(); done('stay'); };  // Esc
        dialog.showModal();
    });
}

// Before leaving a tab: true to go on, false to stay
async function guardNavigation(tab) {
    const container = document.getElementById(`tab-${tab}`);
    if (!container) return true;
    const forms = Object.keys(FORMS).filter(id => {
        const el = document.getElementById(id);
        return el && container.contains(el) && isShown(el);
    });
    const dirty = forms.filter(id => isFormDirty(id));

    if (dirty.length > 0) {
        const choice = await askUnsaved(dirty.map(id => FORMS[id].name));
        if (choice === 'stay') return false;
        for (const id of dirty) {
            if (choice === 'save') {
                await FORMS[id].save();
                if (isFormDirty(id)) return false;  // not saved (e.g. a required field is missing)
            } else {
                FORMS[id].discard();
                markFormClean(id);
            }
        }
    }

    // Close edit forms that were open but untouched, so the tab reopens on its list
    forms.filter(id => FORMS[id].popup && isShown(document.getElementById(id)))
        .forEach(id => FORMS[id].discard());
    return true;
}

// ---------------------------------------------------------------------------

// Initialize
document.addEventListener('DOMContentLoaded', async () => {
    // Open the tab from the URL hash, else the page used last, else Status
    let target = window.location.hash.substring(1);
    if (!pageOfTab(TAB_ALIASES[target] || target) && !PAGES[target]) {
        try { target = localStorage.getItem(PAGE_KEY); } catch (e) { target = null; }
    }
    if (target) await switchTab(target);

    // A typed or bookmarked #tab link while the page is open
    window.addEventListener('hashchange', async () => {
        const wanted = window.location.hash.substring(1);
        if (wanted === currentTab()) return;
        if (!(await switchTab(wanted))) history.replaceState(null, '', `#${currentTab()}`);
    });

    await loadConfig();
    await refreshStatus();
    await loadLoggingStatus();

    // Auto-connect ASCOM devices on page load
    await autoConnectDevices();

    // The page's one status poll: status bar, Status tab and weather readings
    setInterval(refreshStatus, 5000);
    document.addEventListener('visibilitychange', () => { if (!document.hidden) refreshStatus(); });
});

// Load configuration
async function loadConfig() {
    try {
        const response = await fetch('/api/config');
        config = await response.json();
        await loadHaConnection();
        renderAll();
    } catch (error) {
        showNotification('Failed to load configuration', 'error');
        console.error(error);
    }
}

// Save configuration
async function saveConfig() {
    try {
        const response = await fetch('/api/config', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify(config)
        });

        if (response.ok) {
            showNotification('Configuration saved successfully', 'success');
            return true;
        } else {
            const error = await response.text();
            showNotification(`Failed to save: ${error}`, 'error');
            return false;
        }
    } catch (error) {
        showNotification('Failed to save configuration', 'error');
        console.error(error);
        return false;
    }
}

// Refresh status: the page's one poll. Fetches monitor, group and weather status
// together, then fills the status bar and the Status tab.
let statusRefreshing = false;
let statusRefreshQueued = false;
// Changes made from the Status page (toggles, connect). While one is in flight, or if
// one started after a poll began, that poll's data may predate it, so it isn't drawn
// (it would flip a toggle back); a fresh poll runs once the change has finished.
let statusChanges = 0;
let pendingChanges = 0;

async function changeThenRefresh(change) {
    pendingChanges++;
    statusChanges++;
    try {
        return await change();
    } finally {
        pendingChanges--;
        statusChanges++;
        refreshStatus();
    }
}

async function refreshStatus() {
    if (statusRefreshing || pendingChanges > 0) {
        statusRefreshQueued = true;  // run again when the current poll or change is done
        return;
    }
    statusRefreshing = true;
    statusRefreshQueued = false;
    const changesAtStart = statusChanges;
    try {
        const [status, groupStatuses, weatherStatuses] = await Promise.all([
            fetch('/api/status').then(r => r.json()),
            fetch('/api/groups/status').then(r => r.ok ? r.json() : []).catch(() => []),
            fetch('/api/weather/status').then(r => r.ok ? r.json() : []).catch(() => [])
        ]);
        if (statusChanges !== changesAtStart) {
            statusRefreshQueued = true;  // a change was made meanwhile: fetch again
            return;
        }

        renderStatusBar(status, groupStatuses, weatherStatuses);
        renderAscomStatus(status);
        renderMonitorStatus(status.monitors, status.weather_monitors);
        renderGroupStatus(groupStatuses, status.monitors);
        renderSwitchStatus(status.switches || []);
        renderWeatherStatus(weatherStatuses);
    } catch (error) {
        console.error('Failed to refresh status:', error);
        const err = document.getElementById('status-error');
        err.textContent = 'No response from Llama Watch: retrying every 5 s';
        err.hidden = false;
    } finally {
        statusRefreshing = false;
        if (statusRefreshQueued && pendingChanges === 0) refreshStatus();
    }
}

// Monitor ids that are members of an enabled group: they count only through their group
function groupedMonitorIds() {
    const ids = new Set();
    Object.values(config.monitor_groups || {}).forEach(group => {
        if (group.enabled && group.members) group.members.forEach(id => ids.add(id));
    });
    return ids;
}

// One line of key states under the nav, plus a red line naming what is unsafe
function renderStatusBar(status, groups, weather) {
    if (status.version) document.getElementById('app-version').textContent = status.version;
    document.getElementById('app-location').textContent = config.location ? ` · ${config.location}` : '';

    document.getElementById('ss-safety').innerHTML = safeHtml(status.is_safe);
    document.getElementById('ss-ascom').innerHTML = status.is_connected
        ? stateHtml('green', 'Connected')
        : stateHtml('orange', 'Disconnected');

    // Monitors that count toward safety on their own (not through a group)
    const grouped = groupedMonitorIds();
    const weatherMonitors = status.weather_monitors || [];
    const counted = [
        ...(status.monitors || []).filter(m => m.enabled && m.include_in_safety && !grouped.has(m.id)),
        ...weatherMonitors.filter(m => m.include_in_safety)
    ];
    const unsafeMonitors = counted.filter(m => !m.is_safe);
    const unsafeGroups = (groups || []).filter(g => g.enabled && !g.is_safe);
    const parts = counted.length + (groups || []).filter(g => g.enabled).length;
    const safeParts = parts - unsafeMonitors.length - unsafeGroups.length;
    document.getElementById('ss-monitors').innerHTML = parts === 0
        ? stateHtml('gray', 'None')
        : stateHtml(safeParts === parts ? 'green' : 'red', `${safeParts}/${parts} safe`);

    const countedWeather = weatherMonitors.filter(m => m.include_in_safety);
    let weatherText;
    if ((weather || []).length === 0) {
        weatherText = stateHtml('gray', 'No sources');
    } else if (countedWeather.length === 0) {
        weatherText = stateHtml('gray', 'Not monitored');
    } else {
        weatherText = safeHtml(countedWeather.every(m => m.is_safe));
    }
    document.getElementById('ss-weather').innerHTML = weatherText;

    const broadcast = config.safety_broadcast || {};
    document.getElementById('ss-broadcast').innerHTML = broadcast.enabled
        ? stateHtml('green', 'Enabled')
        : stateHtml('gray', 'Disabled');

    // Error line: only when the overall state is UNSAFE
    const err = document.getElementById('status-error');
    if (status.is_safe) {
        err.hidden = true;
        return;
    }
    const reasons = [
        ...unsafeMonitors.map(m => m.error ? `${m.name} (${m.error})` : m.name),
        ...unsafeGroups.map(g => `${g.name} (group)`)
    ];
    if (parts === 0) {
        err.textContent = 'No monitors configured: safety cannot be determined';
    } else if (reasons.length === 0) {
        err.textContent = 'Waiting for every monitor to report before showing Safe';
    } else {
        err.textContent = 'UNSAFE: ' + reasons.join(', ');
    }
    err.hidden = false;
}

function renderAscomStatus(status) {
    document.getElementById('ascom-safety').innerHTML = safeHtml(status.is_safe);
    document.getElementById('ascom-connection').innerHTML = status.is_connected
        ? stateHtml('green', 'Connected')
        : stateHtml('orange', 'Disconnected');
    const button = document.getElementById('connection-toggle-btn');
    button.textContent = status.is_connected ? 'Disconnect' : 'Connect';
    button.className = status.is_connected ? 'tbtn small' : 'tbtn small primary';
}

// Comparison text for a monitor, e.g. "< 12" plus whether that is safe
function monitorConditionHtml(m) {
    if (m.monitor_type === 'WEATHER') return conditionText(m);
    const cfg = (config[monitorKind(m.monitor_type).section] || {})[m.id];
    return cfg ? conditionText(cfg) : m.threshold.toFixed(2);
}

// One table row per monitor: status, name, value, condition, last update, Run and Safety toggles
function monitorRowHtml(m) {
    const value = m.current_value !== null && m.current_value !== undefined ? m.current_value.toFixed(2) : '&ndash;';
    const payloadTitle = m.raw_payload ? ` title="Raw payload: ${escapeHtml(m.raw_payload)}"` : '';
    const notSeen = m.enabled && !m.last_update && m.current_value == null;
    // A warning is a read failure the monitor rides out on its last reading until its timeout
    const errorHtml = !m.enabled ? ''
        : m.error ? `<span class="sub${notSeen ? '' : ' err'}">${escapeHtml(m.error)}</span>`
        : m.warning ? `<span class="sub" title="Holding the last reading until the timeout">Holding last reading: ${escapeHtml(m.warning)}</span>`
        : '';
    const id = escapeHtml(m.id);
    const unit = m.unit && value !== '&ndash;' ? ` <span class="muted">${escapeHtml(m.unit)}</span>` : '';
    // A weather station's measurements arrive together, so one can't be stopped on its own
    const runHtml = m.monitor_type === 'WEATHER'
        ? '<span class="muted" title="Weather sources are turned on and off under Data Sources &gt; Weather">&ndash;</span>'
        : miniToggle(m.enabled, `toggleMonitor('${id}', '${m.monitor_type}', this.checked)`, 'Run: stops data collection when off');
    const safetyTitle = m.monitor_type === 'WEATHER'
        ? 'Safety: counts toward overall safety'
        : 'Safety: counts toward overall safety (switches can still use it when off)';
    return `<tr${m.enabled ? '' : ' class="off"'}>` +
        `<td class="nowrap">${monitorStateHtml(m)}</td>` +
        `<td>${escapeHtml(m.name)} <span class="tag">${monitorKind(m.monitor_type).label}</span>${errorHtml}</td>` +
        `<td class="num"${payloadTitle}>${value}${unit}</td>` +
        `<td class="nowrap">${monitorConditionHtml(m)}</td>` +
        `<td class="nowrap">${agoHtml(m.last_update)}</td>` +
        `<td class="center">${runHtml}</td>` +
        `<td class="center">${miniToggle(m.include_in_safety, `toggleMonitorSafety('${id}', '${m.monitor_type}', this.checked)`, safetyTitle)}</td>` +
        `</tr>`;
}

const MONITOR_TABLE_HEAD = '<tr><th>Status</th><th>Monitor</th><th class="num">Value</th><th>Condition</th>' +
    '<th>Updated</th><th class="center">Run</th><th class="center">Safety</th></tr>';

// Render monitor status: MQTT, Alpaca and Home Assistant monitors, then weather thresholds
function renderMonitorStatus(monitors, weatherMonitors) {
    const container = document.getElementById('monitor-status-list');
    monitors = [...(monitors || []), ...(weatherMonitors || [])];

    if (monitors.length === 0) {
        container.innerHTML = emptyHtml('No monitors configured');
        return;
    }

    // Grouped monitors are shown (and evaluated) under their group
    const grouped = groupedMonitorIds();
    const ungroupedMonitors = monitors.filter(m => !grouped.has(m.id));

    if (ungroupedMonitors.length === 0) {
        container.innerHTML = emptyHtml('All monitors are in safety groups (see Safety Groups below)');
        return;
    }

    container.innerHTML = `<table class="wide">${MONITOR_TABLE_HEAD}${ungroupedMonitors.map(monitorRowHtml).join('')}</table>`;
}

// Render all
function renderAll() {
    renderMqttServers();
    renderMqttMonitors();
    renderAlpacaMonitors();
    renderHaMonitors();
    renderMonitorGroups();
    renderSwitches();
    // Settings cards with unsaved edits keep what the user typed
    // Settings cards being edited keep their values; the others show the new config
    const settingsCards = {
        'settings-general': renderSettings,
        'ha-connection': renderHaConnection,
        'settings-switch-device': renderSwitchDeviceSettings,
        'settings-broadcast': renderSafetyBroadcastSettings
    };
    for (const [id, render] of Object.entries(settingsCards)) {
        if (!isFormDirty(id)) { render(); markFormClean(id); }
    }
}

// Toggle monitor enabled/disabled
async function toggleMonitor(id, monitorType, enabled) {
    return changeThenRefresh(async () => {
        const endpoint = `/api/monitors/${monitorKind(monitorType).path}/${id}/toggle`;

        try {
            const response = await fetch(endpoint, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ enabled })
            });

            if (response.ok) {
                showNotification(`Monitor ${enabled ? 'enabled' : 'disabled'} successfully`, 'success');
                await loadConfig();  // the config tables show the new state; changeThenRefresh redraws the status
            } else {
                const error = await response.text();
                showNotification(`Failed to toggle monitor: ${error}`, 'error');
            }
        } catch (error) {
            showNotification('Failed to toggle monitor', 'error');
            console.error(error);
        }
    });
}

// Toggle monitor include_in_safety (separate from enabled)
async function toggleMonitorSafety(id, monitorType, includeInSafety) {
    return changeThenRefresh(async () => {
        const endpoint = `/api/monitors/${monitorKind(monitorType).path}/${id}/toggle-safety`;

        try {
            const response = await fetch(endpoint, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ include_in_safety: includeInSafety })
            });

            if (response.ok) {
                showNotification(`Monitor safety inclusion ${includeInSafety ? 'enabled' : 'disabled'}`, 'success');
                await loadConfig();  // the config tables show the new state; changeThenRefresh redraws the status
            } else {
                const error = await response.text();
                showNotification(`Failed to toggle safety inclusion: ${error}`, 'error');
            }
        } catch (error) {
            showNotification('Failed to toggle safety inclusion', 'error');
            console.error(error);
        }
    });
}

// MQTT Servers
function renderMqttServers() {
    const container = document.getElementById('mqtt-servers-list');
    const servers = Object.values(config.mqtt_servers);

    if (servers.length === 0) {
        container.innerHTML = emptyHtml('No MQTT servers configured');
        return;
    }

    container.innerHTML = '<table class="wide"><tr><th>Server ID</th><th>Host</th><th class="num">Port</th><th>Username</th><th></th></tr>' +
        servers.map(server => {
            const id = escapeHtml(server.id);
            return `<tr>
                <td>${id}</td>
                <td>${escapeHtml(server.host)}</td>
                <td class="num">${server.port}</td>
                <td>${server.username ? escapeHtml(server.username) : '<span class="muted">none</span>'}</td>
                <td class="actions">
                    <button class="tbtn small" onclick="editMqttServer('${id}')">Edit</button>
                    <button class="tbtn small danger" onclick="deleteMqttServer('${id}')">Delete</button>
                </td>
            </tr>`;
        }).join('') + '</table>';
}

function showAddMqttServer() {
    if (!showForm('mqtt-server-form')) return;
    currentEditId = null;
    currentEditType = 'mqtt-server';
    document.getElementById('mqtt-server-id').value = '';
    document.getElementById('mqtt-server-id').disabled = false;
    document.getElementById('mqtt-server-host').value = '';
    document.getElementById('mqtt-server-port').value = '1883';
    document.getElementById('mqtt-server-username').value = '';
    document.getElementById('mqtt-server-password').value = '';
}

function editMqttServer(id) {
    if (!showForm('mqtt-server-form')) return;
    const server = config.mqtt_servers[id];
    if (!server) return;

    currentEditId = id;
    currentEditType = 'mqtt-server';
    document.getElementById('mqtt-server-id').value = server.id;
    document.getElementById('mqtt-server-id').disabled = true; // Can't change ID when editing
    document.getElementById('mqtt-server-host').value = server.host;
    document.getElementById('mqtt-server-port').value = server.port;
    document.getElementById('mqtt-server-username').value = server.username || '';
    document.getElementById('mqtt-server-password').value = server.password || '';
}

function cancelMqttServer() {
    hideForm('mqtt-server-form');
    currentEditId = null;
    currentEditType = null;
}

function saveMqttServer() {
    const id = document.getElementById('mqtt-server-id').value.trim();
    const host = document.getElementById('mqtt-server-host').value.trim();
    const port = parseInt(document.getElementById('mqtt-server-port').value);
    const username = document.getElementById('mqtt-server-username').value.trim();
    const password = document.getElementById('mqtt-server-password').value.trim();

    if (!id || !host || !port) {
        showNotification('Please fill in all required fields', 'error');
        return;
    }

    // Check for duplicate ID when adding new
    if (!currentEditId && config.mqtt_servers[id]) {
        showNotification('Server ID already exists', 'error');
        return;
    }

    config.mqtt_servers[id] = {
        id,
        host,
        port,
        username: username || null,
        password: password || null
    };

    return saveConfig().then(success => {
        if (success) {
            cancelMqttServer();
            renderMqttServers();
            updateMqttServerSelects();
        }
    });
}

function deleteMqttServer(id) {
    if (!confirm(`Delete MQTT server '${id}'?`)) return;

    // Check if any monitors use this server
    const monitors = Object.values(config.mqtt_monitors).filter(m => m.server_id === id);
    if (monitors.length > 0) {
        showNotification(`Cannot delete: ${monitors.length} monitor(s) use this server`, 'error');
        return;
    }

    delete config.mqtt_servers[id];
    return saveConfig().then(success => {
        if (success) {
            renderMqttServers();
        }
    });
}

// MQTT Monitors
function renderMqttMonitors() {
    const container = document.getElementById('mqtt-monitors-list');
    const monitors = Object.values(config.mqtt_monitors);

    if (monitors.length === 0) {
        container.innerHTML = emptyHtml('No MQTT monitors configured');
        return;
    }

    container.innerHTML = '<table class="wide"><tr><th>Monitor</th><th>Server / Topic</th><th>JSON Path</th><th>Condition</th><th>State</th><th></th></tr>' +
        monitors.map(monitor => {
            const id = escapeHtml(monitor.id);
            return `<tr${monitor.enabled === false ? ' class="off"' : ''}>
                <td>${escapeHtml(monitor.name)}<span class="sub">${id}</span></td>
                <td>${escapeHtml(monitor.server_id)}<span class="sub mono">${escapeHtml(monitor.topic)}</span></td>
                <td>${monitor.json_path ? `<span class="mono">${escapeHtml(monitor.json_path)}</span>` : '<span class="muted">raw value</span>'}</td>
                <td class="nowrap">${conditionText(monitor)}</td>
                <td class="nowrap">${monitorConfigStateHtml(monitor)}</td>
                <td class="actions">
                    <button class="tbtn small" onclick="editMqttMonitor('${id}')">Edit</button>
                    <button class="tbtn small danger" onclick="deleteMqttMonitor('${id}')">Delete</button>
                </td>
            </tr>`;
        }).join('') + '</table>';
}

// "< 12 (unsafe when true)" for a monitor config
function conditionText(monitor) {
    return `${getOperatorSymbol(monitor.operator)} ${monitor.threshold}` +
        `<span class="sub">${monitor.safe_when_true ? 'safe' : 'unsafe'} when true</span>`;
}

// Enabled / Disabled, and whether it counts toward safety
function monitorConfigStateHtml(monitor) {
    if (monitor.enabled === false) return stateHtml('gray', 'Disabled');
    return monitor.include_in_safety === false
        ? 'Enabled<span class="sub">not in safety</span>'
        : 'Enabled';
}

function updateMqttServerSelects() {
    const select = document.getElementById('mqtt-monitor-server');
    const servers = Object.values(config.mqtt_servers);

    select.innerHTML = servers.map(server =>
        `<option value="${server.id}">${server.id} (${server.host})</option>`
    ).join('');
}

function showAddMqttMonitor() {
    if (!showForm('mqtt-monitor-form')) return;
    updateMqttServerSelects();
    currentEditId = null;
    currentEditType = 'mqtt-monitor';
    document.getElementById('mqtt-monitor-id').value = '';
    document.getElementById('mqtt-monitor-id').disabled = false;
    document.getElementById('mqtt-monitor-name').value = '';
    document.getElementById('mqtt-monitor-topic').value = '';
    document.getElementById('mqtt-monitor-json-path').value = '';
    document.getElementById('mqtt-monitor-threshold').value = '';
    document.getElementById('mqtt-monitor-operator').value = 'greaterthan';
    document.getElementById('mqtt-monitor-safe-when-true').checked = true;
    document.getElementById('mqtt-monitor-timeout').value = '300';
    document.getElementById('mqtt-monitor-hold-time').value = '0';
    // Switch integration fields
    document.getElementById('mqtt-monitor-include-in-safety').checked = true;
}

function editMqttMonitor(id) {
    if (!showForm('mqtt-monitor-form')) return;
    const monitor = config.mqtt_monitors[id];
    if (!monitor) return;

    updateMqttServerSelects();
    currentEditId = id;
    currentEditType = 'mqtt-monitor';
    document.getElementById('mqtt-monitor-id').value = monitor.id;
    document.getElementById('mqtt-monitor-id').disabled = true; // Can't change ID when editing
    document.getElementById('mqtt-monitor-name').value = monitor.name;
    document.getElementById('mqtt-monitor-server').value = monitor.server_id;
    document.getElementById('mqtt-monitor-topic').value = monitor.topic;
    document.getElementById('mqtt-monitor-json-path').value = monitor.json_path || '';
    document.getElementById('mqtt-monitor-threshold').value = monitor.threshold;
    document.getElementById('mqtt-monitor-operator').value = monitor.operator;
    document.getElementById('mqtt-monitor-safe-when-true').checked = monitor.safe_when_true;
    document.getElementById('mqtt-monitor-timeout').value = monitor.timeout_seconds || 300;
    document.getElementById('mqtt-monitor-hold-time').value = monitor.hold_time_seconds || 0;
    const includeInSafety = monitor.include_in_safety !== undefined ? monitor.include_in_safety : true;
    document.getElementById('mqtt-monitor-include-in-safety').checked = includeInSafety;
}

function cancelMqttMonitor() {
    hideForm('mqtt-monitor-form');
    currentEditId = null;
    currentEditType = null;
}

function saveMqttMonitor() {
    const id = document.getElementById('mqtt-monitor-id').value.trim();
    const name = document.getElementById('mqtt-monitor-name').value.trim();
    const server_id = document.getElementById('mqtt-monitor-server').value;
    const topic = document.getElementById('mqtt-monitor-topic').value.trim();
    const json_path_raw = document.getElementById('mqtt-monitor-json-path').value.trim();
    const threshold = parseFloat(document.getElementById('mqtt-monitor-threshold').value);
    const operator = document.getElementById('mqtt-monitor-operator').value;
    const safe_when_true = document.getElementById('mqtt-monitor-safe-when-true').checked;
    const timeout_seconds = parseInt(document.getElementById('mqtt-monitor-timeout').value);
    const hold_time_seconds = parseInt(document.getElementById('mqtt-monitor-hold-time').value);
    const include_in_safety = document.getElementById('mqtt-monitor-include-in-safety').checked;

    if (!id || !name || !server_id || !topic || isNaN(threshold) || isNaN(timeout_seconds) || isNaN(hold_time_seconds) || hold_time_seconds < 0) {
        showNotification('Please fill in all required fields', 'error');
        return;
    }

    // Check for duplicate ID when adding new
    if (!currentEditId && config.mqtt_monitors[id]) {
        showNotification('Monitor ID already exists', 'error');
        return;
    }

    // Preserve enabled state when editing
    const existingEnabled = currentEditId && config.mqtt_monitors[currentEditId]
        ? config.mqtt_monitors[currentEditId].enabled
        : true;

    config.mqtt_monitors[id] = {
        id,
        name,
        server_id,
        topic,
        json_path: json_path_raw || null,
        threshold,
        operator,
        safe_when_true,
        timeout_seconds,
        hold_time_seconds,
        enabled: existingEnabled,
        include_in_safety
    };

    return saveConfig().then(success => {
        if (success) {
            cancelMqttMonitor();
            renderMqttMonitors();
        }
    });
}

function deleteMqttMonitor(id) {
    if (!confirm(`Delete MQTT monitor '${id}'?`)) return;

    delete config.mqtt_monitors[id];
    return saveConfig().then(success => {
        if (success) {
            renderMqttMonitors();
        }
    });
}

// Alpaca Monitors
function renderAlpacaMonitors() {
    const container = document.getElementById('alpaca-monitors-list');
    const monitors = Object.values(config.alpaca_monitors);

    if (monitors.length === 0) {
        container.innerHTML = emptyHtml('No Alpaca monitors configured');
        return;
    }

    container.innerHTML = '<table class="wide"><tr><th>Monitor</th><th>Host</th><th>Device</th><th>Property</th><th>Condition</th><th>State</th><th></th></tr>' +
        monitors.map(monitor => {
            const id = escapeHtml(monitor.id);
            return `<tr${monitor.enabled === false ? ' class="off"' : ''}>
                <td>${escapeHtml(monitor.name)}<span class="sub">${id}</span></td>
                <td class="nowrap">${escapeHtml(monitor.host)}:${monitor.port}</td>
                <td class="nowrap">${escapeHtml(monitor.device_type)} #${monitor.device_number}</td>
                <td class="mono">${escapeHtml(alpacaReadsText(monitor))}</td>
                <td class="nowrap">${conditionText(monitor)}</td>
                <td class="nowrap">${monitorConfigStateHtml(monitor)}</td>
                <td class="actions">
                    <button class="tbtn small" onclick="editAlpacaMonitor('${id}')">Edit</button>
                    <button class="tbtn small danger" onclick="deleteAlpacaMonitor('${id}')">Delete</button>
                </td>
            </tr>`;
        }).join('') + '</table>';
}

function showAddAlpacaMonitor() {
    if (!showForm('alpaca-monitor-form')) return;
    currentEditId = null;
    currentEditType = 'alpaca-monitor';
    document.getElementById('alpaca-monitor-id').value = '';
    document.getElementById('alpaca-monitor-id').disabled = false;
    delete document.getElementById('alpaca-monitor-id').dataset.auto;
    document.getElementById('alpaca-monitor-name').value = '';
    document.getElementById('alpaca-monitor-host').value = '';
    document.getElementById('alpaca-monitor-port').value = '11111';
    document.getElementById('alpaca-monitor-device-type').value = '';
    document.getElementById('alpaca-monitor-device-number').value = '0';
    document.getElementById('alpaca-monitor-property').value = '';
    document.getElementById('alpaca-monitor-threshold').value = '';
    document.getElementById('alpaca-monitor-operator').value = 'greaterthan';
    document.getElementById('alpaca-monitor-safe-when-true').checked = true;
    document.getElementById('alpaca-monitor-timeout').value = '300';
    document.getElementById('alpaca-monitor-hold-time').value = '0';
    document.getElementById('alpaca-monitor-include-in-safety').checked = true;
    alpacaDeviceTypeChanged();
}

function editAlpacaMonitor(id) {
    if (!showForm('alpaca-monitor-form')) return;
    const monitor = config.alpaca_monitors[id];
    if (!monitor) return;

    currentEditId = id;
    currentEditType = 'alpaca-monitor';
    document.getElementById('alpaca-monitor-id').value = monitor.id;
    document.getElementById('alpaca-monitor-id').disabled = true;
    document.getElementById('alpaca-monitor-name').value = monitor.name;
    document.getElementById('alpaca-monitor-host').value = monitor.host;
    document.getElementById('alpaca-monitor-port').value = monitor.port;
    document.getElementById('alpaca-monitor-device-type').value = monitor.device_type;
    document.getElementById('alpaca-monitor-device-number').value = monitor.device_number;
    document.getElementById('alpaca-monitor-property').value = monitor.property;
    document.getElementById('alpaca-monitor-threshold').value = monitor.threshold;
    document.getElementById('alpaca-monitor-operator').value = monitor.operator;
    document.getElementById('alpaca-monitor-safe-when-true').checked = monitor.safe_when_true;
    document.getElementById('alpaca-monitor-timeout').value = monitor.timeout_seconds || 300;
    document.getElementById('alpaca-monitor-hold-time').value = monitor.hold_time_seconds || 0;
    const includeInSafety = monitor.include_in_safety !== undefined ? monitor.include_in_safety : true;
    document.getElementById('alpaca-monitor-include-in-safety').checked = includeInSafety;
    alpacaDeviceTypeChanged(monitor.switch_id ?? 0);
}

// What an Alpaca monitor reads, for the monitors table.
function alpacaReadsText(monitor) {
    const type = (monitor.device_type || '').toLowerCase();
    if (type === 'switch') return `switch ${monitor.switch_id ?? 0}`;
    if (type === 'safetymonitor' && !monitor.property) return 'issafe';
    return monitor.property;
}

// --- Device-type dependent fields: switches pick a switch, safety monitors default to IsSafe ---
let alpacaSwitches = [];

function alpacaDeviceType() {
    return document.getElementById('alpaca-monitor-device-type').value.trim().toLowerCase();
}

function alpacaDeviceTypeChanged(selectedSwitchId) {
    const type = alpacaDeviceType();
    const isSwitch = type === 'switch';
    document.getElementById('alpaca-monitor-property-group').style.display = isSwitch ? 'none' : '';
    document.getElementById('alpaca-monitor-switch-group').style.display = isSwitch ? '' : 'none';
    const label = document.getElementById('alpaca-monitor-property-label');
    const prop = document.getElementById('alpaca-monitor-property');
    const info = document.getElementById('alpaca-monitor-property-info');
    if (type === 'safetymonitor') {
        label.textContent = 'Property';
        prop.placeholder = 'issafe';
        info.textContent = 'Optional: leave empty to read IsSafe.';
        if (!currentEditId && document.getElementById('alpaca-monitor-threshold').value === '') {
            document.getElementById('alpaca-monitor-threshold').value = '1';
            document.getElementById('alpaca-monitor-operator').value = 'equal';
            document.getElementById('alpaca-monitor-safe-when-true').checked = true;
        }
    } else {
        label.textContent = 'Property *';
        prop.placeholder = 'e.g., cloudcover';
        info.textContent = 'Property name in lowercase (e.g., cloudcover)';
    }
    if (isSwitch) loadAlpacaSwitches(selectedSwitchId);
}

async function loadAlpacaSwitches(selectedId) {
    const select = document.getElementById('alpaca-monitor-switch-id');
    const info = document.getElementById('alpaca-monitor-switch-info');
    const host = document.getElementById('alpaca-monitor-host').value.trim();
    const port = parseInt(document.getElementById('alpaca-monitor-port').value);
    const device_number = parseInt(document.getElementById('alpaca-monitor-device-number').value) || 0;
    const keep = selectedId ?? (select.value !== '' ? parseInt(select.value) : 0);
    alpacaSwitches = [];
    select.innerHTML = `<option value="${keep}">Switch ${keep}</option>`;
    alpacaRefreshAutoId();
    if (!host || !port) {
        info.textContent = 'Enter the host and port to list the switches.';
        return;
    }
    info.textContent = 'Reading switches from the device...';
    try {
        const response = await fetch('/api/alpaca/switches', {
            method: 'POST',
            headers: {'Content-Type': 'application/json'},
            body: JSON.stringify({host, port, device_number})
        });
        if (!response.ok) throw new Error((await response.text()) || `HTTP ${response.status}`);
        alpacaSwitches = await response.json();
    } catch (error) {
        info.textContent = `Couldn't read the switch list (${error.message}). Switch ${keep} will be read.`;
        return;
    }
    if (alpacaSwitches.length === 0) {
        info.textContent = 'The device reports no switches.';
        return;
    }
    select.innerHTML = alpacaSwitches.map(sw =>
        `<option value="${sw.id}">${sw.id}: ${escapeHtml(sw.name)}</option>`).join('');
    select.value = alpacaSwitches.some(sw => sw.id === keep) ? keep : alpacaSwitches[0].id;
    // New monitors: fill in the condition for the chosen switch. Edits keep theirs.
    alpacaSwitchChanged(!currentEditId);
}

// A monitor ID from host, port, device and (for switches) the switch, made unique
// among the configured monitors: switch-192-168-2-174-11112-0-sw1, then -2, -3, ...
function alpacaAutoMonitorId() {
    const v = k => document.getElementById(`alpaca-monitor-${k}`).value.trim();
    const type = alpacaDeviceType();
    const parts = [type, v('host').replace(/[^A-Za-z0-9]+/g, '-'), v('port'), v('device-number')];
    if (type === 'switch') parts.push(`sw${v('switch-id') || 0}`);
    const base = parts.filter(Boolean).join('-').toLowerCase();
    let id = base;
    for (let n = 2; config.alpaca_monitors[id]; n++) id = `${base}-${n}`;
    return id;
}

function alpacaRefreshAutoId() {
    const idField = document.getElementById('alpaca-monitor-id');
    if (!currentEditId && idField.dataset.auto) idField.value = alpacaAutoMonitorId();
}

function alpacaSwitchChanged(autofill) {
    alpacaRefreshAutoId();
    const id = parseInt(document.getElementById('alpaca-monitor-switch-id').value);
    const sw = alpacaSwitches.find(s => s.id === id);
    const info = document.getElementById('alpaca-monitor-switch-info');
    if (!sw) return;
    const now = sw.value === null || sw.value === undefined ? '' : `, now ${sw.value}`;
    info.textContent = `${sw.description ? sw.description + ' ' : ''}(range ${sw.min} to ${sw.max}${now})`;
    if (!autofill) return;
    const isBoolean = sw.min === 0 && sw.max === 1 && sw.step === 1;
    if (isBoolean) {
        // "On" means the named condition is present. Conditions that are bad news
        // (cloudy, rain, ...) are unsafe when on; anything else is safe when on.
        const badWhenOn = /cloud|rain|wet|snow|wind|fog|dew|unsafe|alarm|alert|storm/i.test(sw.name);
        document.getElementById('alpaca-monitor-threshold').value = '1';
        document.getElementById('alpaca-monitor-operator').value = 'equal';
        document.getElementById('alpaca-monitor-safe-when-true').checked = !badWhenOn;
    } else {
        document.getElementById('alpaca-monitor-threshold').value = '';
        document.getElementById('alpaca-monitor-operator').value = 'lessthan';
        document.getElementById('alpaca-monitor-safe-when-true').checked = true;
    }
}

function cancelAlpacaMonitor() {
    hideForm('alpaca-monitor-form');
    currentEditId = null;
    currentEditType = null;
}

function saveAlpacaMonitor() {
    const id = document.getElementById('alpaca-monitor-id').value.trim();
    const name = document.getElementById('alpaca-monitor-name').value.trim();
    const host = document.getElementById('alpaca-monitor-host').value.trim();
    const port = parseInt(document.getElementById('alpaca-monitor-port').value);
    const device_type = document.getElementById('alpaca-monitor-device-type').value.trim();
    const device_number = parseInt(document.getElementById('alpaca-monitor-device-number').value);
    const typeLower = device_type.toLowerCase();
    const isSwitch = typeLower === 'switch';
    const property = isSwitch ? '' : document.getElementById('alpaca-monitor-property').value.trim();
    const switch_id = parseInt(document.getElementById('alpaca-monitor-switch-id').value);
    const propertyRequired = !isSwitch && typeLower !== 'safetymonitor';
    const threshold = parseFloat(document.getElementById('alpaca-monitor-threshold').value);
    const operator = document.getElementById('alpaca-monitor-operator').value;
    const safe_when_true = document.getElementById('alpaca-monitor-safe-when-true').checked;
    const timeout_seconds = parseInt(document.getElementById('alpaca-monitor-timeout').value);
    const hold_time_seconds = parseInt(document.getElementById('alpaca-monitor-hold-time').value);
    const include_in_safety = document.getElementById('alpaca-monitor-include-in-safety').checked;

    if (!id || !name || !host || !port || !device_type || isNaN(device_number) || (propertyRequired && !property) || (isSwitch && isNaN(switch_id)) || isNaN(threshold) || isNaN(timeout_seconds) || isNaN(hold_time_seconds) || hold_time_seconds < 0) {
        showNotification('Please fill in all required fields', 'error');
        return;
    }

    // Check for duplicate ID when adding new
    if (!currentEditId && config.alpaca_monitors[id]) {
        showNotification('Monitor ID already exists', 'error');
        return;
    }

    // Preserve enabled state when editing
    const existingEnabled = currentEditId && config.alpaca_monitors[currentEditId]
        ? config.alpaca_monitors[currentEditId].enabled
        : true;

    config.alpaca_monitors[id] = {
        id,
        name,
        host,
        port,
        device_type,
        device_number,
        property,
        ...(isSwitch ? {switch_id} : {}),
        threshold,
        operator,
        safe_when_true,
        timeout_seconds,
        hold_time_seconds,
        enabled: existingEnabled,
        include_in_safety
    };

    return saveConfig().then(success => {
        if (success) {
            cancelAlpacaMonitor();
            renderAlpacaMonitors();
        }
    });
}

function deleteAlpacaMonitor(id) {
    if (!confirm(`Delete Alpaca monitor '${id}'?`)) return;

    delete config.alpaca_monitors[id];
    return saveConfig().then(success => {
        if (success) {
            renderAlpacaMonitors();
        }
    });
}

// Settings
function renderSettings() {
    document.getElementById('device-name').value = config.device_name || 'LLAMA Safety Monitor';
    document.getElementById('device-location').value = config.location || '';
    document.getElementById('server-port').value = config.server_port || 8080;
}

function saveSettings() {
    config.device_name = document.getElementById('device-name').value.trim();
    config.location = document.getElementById('device-location').value.trim();
    config.server_port = parseInt(document.getElementById('server-port').value);

    return saveConfig().then(success => {
        if (success) {
            markFormClean('settings-general');
            refreshStatus();  // the header shows the location
            showNotification('Settings saved. Note: Server port and location changes require restart.', 'success');
        }
    });
}

// Switch Device Settings
function renderSwitchDeviceSettings() {
    const switchDevice = config.switch_device || {
        enabled: true,
        name: null,
        description: null,
        auto_connect: true
    };

    document.getElementById('switch-device-enabled').checked = switchDevice.enabled !== false;
    document.getElementById('switch-device-name').value = switchDevice.name || '';
    document.getElementById('switch-device-description').value = switchDevice.description || '';
    document.getElementById('switch-device-auto-connect').checked = switchDevice.auto_connect !== false;
}

function saveSwitchDeviceSettings() {
    const enabled = document.getElementById('switch-device-enabled').checked;
    const name = document.getElementById('switch-device-name').value.trim();
    const description = document.getElementById('switch-device-description').value.trim();
    const auto_connect = document.getElementById('switch-device-auto-connect').checked;

    config.switch_device = {
        enabled,
        name: name || null,
        description: description || null,
        auto_connect
    };

    return saveConfig().then(success => {
        if (success) {
            markFormClean('settings-switch-device');
            showNotification('Switch device settings saved. Changes take effect after reload.', 'success');
        }
    });
}

// UDP Safety Broadcast Settings
function renderSafetyBroadcastSettings() {
    const broadcast = config.safety_broadcast || {};
    document.getElementById('safety-broadcast-enabled').checked = broadcast.enabled === true;
    document.getElementById('safety-broadcast-name').value = broadcast.name || 'Llama-Watch';
    document.getElementById('safety-broadcast-address').value = broadcast.broadcast_address || '255.255.255.255';
    document.getElementById('safety-broadcast-port').value = broadcast.port || 23435;
    document.getElementById('safety-broadcast-interval').value = broadcast.interval_seconds || 30;
    document.getElementById('safety-broadcast-interface').value = broadcast.interface || '0.0.0.0';
}

function saveSafetyBroadcastSettings() {
    const previous = config.safety_broadcast;
    config.safety_broadcast = {
        enabled: document.getElementById('safety-broadcast-enabled').checked,
        name: document.getElementById('safety-broadcast-name').value.trim() || 'Llama-Watch',
        broadcast_address: document.getElementById('safety-broadcast-address').value.trim() || '255.255.255.255',
        port: parseInt(document.getElementById('safety-broadcast-port').value) || 23435,
        interval_seconds: parseInt(document.getElementById('safety-broadcast-interval').value) || 30,
        interface: document.getElementById('safety-broadcast-interface').value.trim() || '0.0.0.0'
    };

    return saveConfig().then(success => {
        if (success) {
            markFormClean('settings-broadcast');
            showNotification('Safety broadcast settings saved', 'success');
        } else {
            config.safety_broadcast = previous;
        }
    });
}

// Logging
async function loadLoggingStatus() {
    try {
        const response = await fetch('/api/logging/status');
        loggingStatus = await response.json();
        renderLoggingStatus();
    } catch (error) {
        console.error('Failed to load logging status:', error);
    }
}

function renderLoggingStatus() {
    document.getElementById('logging-enabled').checked = loggingStatus.enabled;

    const container = document.getElementById('log-files-list');

    if (loggingStatus.files.length === 0) {
        container.innerHTML = emptyHtml('No log files available');
        return;
    }

    container.innerHTML = '<table><tr><th>Log File</th><th class="num">Size</th><th>Modified</th><th></th></tr>' +
        loggingStatus.files.map(file => {
            const sizeKB = (file.size / 1024).toFixed(1);
            const modified = file.modified ? new Date(file.modified).toLocaleString() : 'Unknown';
            const isCurrent = file.filename === loggingStatus.current_file;
            return `<tr>
                <td class="mono">${escapeHtml(file.filename)}${isCurrent ? ' <span class="tag">current</span>' : ''}</td>
                <td class="num">${sizeKB} KB</td>
                <td class="nowrap">${modified}</td>
                <td class="actions"><button class="tbtn small" onclick="downloadLogFile('${escapeHtml(file.filename)}')">Download</button></td>
            </tr>`;
        }).join('') + '</table>';
}

async function toggleLogging(enabled) {
    try {
        const response = await fetch('/api/logging/toggle', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ enabled })
        });

        if (response.ok) {
            showNotification(`Logging ${enabled ? 'enabled' : 'disabled'}`, 'success');
            await loadLoggingStatus();
        } else {
            const error = await response.text();
            showNotification(`Failed to toggle logging: ${error}`, 'error');
            // Revert checkbox
            document.getElementById('logging-enabled').checked = !enabled;
        }
    } catch (error) {
        showNotification('Failed to toggle logging', 'error');
        console.error(error);
        // Revert checkbox
        document.getElementById('logging-enabled').checked = !enabled;
    }
}

function downloadCurrentLog() {
    window.location.href = '/api/logging/download';
}

function downloadLogFile(filename) {
    window.location.href = `/api/logging/download/${encodeURIComponent(filename)}`;
}

// Auto-connect ASCOM devices on page load
async function autoConnectDevices() {
    try {
        // Connect Safety Monitor
        await fetch('/api/v1/safetymonitor/0/connected', {
            method: 'PUT',
            headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
            body: 'Connected=true'
        });

        // Weather (ObservingConditions) devices honour auto_connect server-side when created

        // Connect switch device if auto_connect enabled
        if (config.switch_device && config.switch_device.enabled && config.switch_device.auto_connect) {
            await fetch('/api/v1/switch/0/connected', {
                method: 'PUT',
                headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
                body: 'Connected=true'
            });
        }

        console.log('Auto-connected ASCOM devices');
    } catch (error) {
        console.error('Failed to auto-connect devices:', error);
    }
}

// Toggle ASCOM connection state
async function toggleConnection() {
    return changeThenRefresh(async () => {
        try {
            // Get current state from the button text
            const connectionBtn = document.getElementById('connection-toggle-btn');
            const isCurrentlyConnected = connectionBtn.textContent === 'Disconnect';
            const newState = !isCurrentlyConnected;

            const response = await fetch('/api/v1/safetymonitor/0/connected', {
                method: 'PUT',
                headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
                body: `Connected=${newState}`
            });

            if (response.ok) {
                showNotification(`ASCOM device ${newState ? 'connected' : 'disconnected'}`, 'success');
            } else {
                const error = await response.text();
                showNotification(`Failed to toggle connection: ${error}`, 'error');
            }
        } catch (error) {
            showNotification('Failed to toggle connection', 'error');
            console.error(error);
        }
    });
}

// Utilities
function getOperatorSymbol(operator) {
    switch (operator) {
        case 'greaterthan': return '>';
        case 'lessthan': return '<';
        case 'equal': return '=';
        default: return operator;
    }
}

function showNotification(message, type) {
    const notification = document.createElement('div');
    notification.className = `notification ${type}`;
    notification.textContent = message;
    document.body.appendChild(notification);

    setTimeout(() => {
        notification.remove();
    }, 3000);
}

// ============================================================================
// Switch Status Display
// ============================================================================

function triggeredHtml(isTriggered) {
    return isTriggered ? stateHtml('red', 'Triggered') : stateHtml('green', 'Not Triggered');
}

function renderSwitchStatus(switches) {
    const container = document.getElementById('switches-status-list');
    const section = document.getElementById('switches-status-section');

    if (!switches || switches.length === 0) {
        section.hidden = true;
        return;
    }

    section.hidden = false;

    container.innerHTML = switches.map(sw => {
        // Format logic description
        let logicText = '';
        if (sw.logic === 'any') {
            logicText = 'ANY source triggered (OR)';
        } else if (sw.logic === 'all') {
            logicText = 'ALL sources triggered (AND)';
        } else if (sw.logic && sw.logic.min_of) {
            logicText = `At least ${sw.logic.min_of.count} of ${sw.source_states.length} sources`;
        }

        let stateText;
        if (!sw.enabled) {
            stateText = stateHtml('gray', 'Disabled');
        } else if (sw.pending_is_triggered != null && sw.pending_since) {
            const now = sw.is_triggered ? 'Triggered' : 'Not Triggered';
            const next = sw.pending_is_triggered ? 'Triggered' : 'Not Triggered';
            stateText = stateHtml('orange', `${now} &rarr; ${next}`) +
                ` <span class="muted">in ${pendingRemaining(sw.pending_since, sw.hold_time_seconds)}s</span>`;
        } else {
            stateText = triggeredHtml(sw.is_triggered);
        }

        const sourcesHtml = sw.source_states.map(source => `<tr>
                <td class="nowrap">${triggeredHtml(source.is_triggered)}</td>
                <td>${escapeHtml(source.monitor_name)}${source.error ? `<span class="sub err">${escapeHtml(source.error)}</span>` : ''}</td>
                <td class="num">${source.current_value !== null && source.current_value !== undefined ? source.current_value.toFixed(2) : '&ndash;'}</td>
            </tr>`).join('');

        return `<div class="block-head">
                <strong>${escapeHtml(sw.name)}</strong>
                <span>${stateText}</span>
                <span class="muted">${logicText}${sw.hold_time_seconds > 0 ? ` &middot; hold ${sw.hold_time_seconds}s` : ''} &middot; updated ${agoText(sw.last_update)}</span>
            </div>
            ${sw.error ? `<p class="err block-note">${escapeHtml(sw.error)}</p>` : ''}
            <table><tr><th>Source</th><th>Monitor</th><th class="num">Value</th></tr>${sourcesHtml}</table>`;
    }).join('');
}

// Render group status
function renderGroupStatus(groups, allMonitors) {
    const container = document.getElementById('groups-status-list');
    const section = document.getElementById('groups-status-section');

    if (!groups || groups.length === 0) {
        section.hidden = true;
        return;
    }

    section.hidden = false;

    // Build a map of monitor id -> full monitor data for detailed display
    const monitorMap = {};
    if (allMonitors) {
        allMonitors.forEach(m => monitorMap[m.id] = m);
    }

    container.innerHTML = groups.map(group => {
        // Format logic description
        let logicText = '';
        if (group.logic === 'any') {
            logicText = 'Unsafe if ANY member is unsafe (OR)';
        } else if (group.logic === 'all') {
            logicText = 'Unsafe only if ALL members are unsafe (AND)';
        } else if (group.logic && group.logic.min_of) {
            logicText = `Unsafe if at least ${group.logic.min_of.count} of ${group.member_statuses.length} members are unsafe`;
        }

        const stateText = group.enabled ? safeHtml(group.is_safe) : stateHtml('gray', 'Disabled');

        // Members with full monitor data use the same row as the Monitors table
        const membersHtml = group.member_statuses.map(member => {
            const full = monitorMap[member.id];
            if (full) return monitorRowHtml(full);
            return `<tr>
                <td class="nowrap">${safeHtml(member.is_safe)}</td>
                <td>${escapeHtml(member.name)}${member.error ? `<span class="sub err">${escapeHtml(member.error)}</span>` : ''}</td>
                <td></td><td></td><td></td><td></td><td></td>
            </tr>`;
        }).join('');

        return `<div class="block-head">
                <strong>${escapeHtml(group.name)}</strong>
                <span>${stateText}</span>
                <span class="muted">${logicText}</span>
            </div>
            ${group.description ? `<p class="muted block-note">${escapeHtml(group.description)}</p>` : ''}
            ${group.error ? `<p class="err block-note">${escapeHtml(group.error)}</p>` : ''}
            <table class="wide">${MONITOR_TABLE_HEAD}${membersHtml}</table>`;
    }).join('');
}

// ============================================================================
// Switch Configuration
// ============================================================================

function renderSwitches() {
    const container = document.getElementById('switches-list');
    const switches = Object.values(config.switches || {});

    if (switches.length === 0) {
        container.innerHTML = emptyHtml('No switches configured. Create switches to aggregate multiple monitors.');
        return;
    }

    container.innerHTML = '<table class="wide"><tr><th>Switch</th><th>Logic</th><th class="num">Sources</th><th class="num">Hold</th><th>State</th><th></th></tr>' +
        switches.map(sw => {
            let logicText = '';
            if (sw.logic === 'any') {
                logicText = 'ANY (OR)';
            } else if (sw.logic === 'all') {
                logicText = 'ALL (AND)';
            } else if (sw.logic && sw.logic.min_of) {
                logicText = `MIN ${sw.logic.min_of.count} of ${sw.sources.length}`;
            }
            const id = escapeHtml(sw.id);
            return `<tr${sw.enabled ? '' : ' class="off"'}>
                <td>${escapeHtml(sw.name)}<span class="sub">${id}</span></td>
                <td class="nowrap">${logicText}</td>
                <td class="num">${sw.sources.length}</td>
                <td class="num">${sw.hold_time_seconds}s</td>
                <td class="nowrap">${enabledHtml(sw.enabled)}</td>
                <td class="actions">
                    <button class="tbtn small" onclick="editSwitch('${id}')">Edit</button>
                    <button class="tbtn small danger" onclick="deleteSwitch('${id}')">Delete</button>
                </td>
            </tr>`;
        }).join('') + '</table>';
}

function toggleSwitchLogicOptions() {
    const logic = document.getElementById('switch-logic').value;
    document.getElementById('switch-min-count-group').style.display = logic === 'min_of' ? 'block' : 'none';
}

// Checkbox list of all MQTT, Alpaca and Home Assistant monitors, for group members and switch sources
function monitorCheckListHtml(checkboxClass) {
    const mqttMonitors = Object.values(config.mqtt_monitors || {});
    const alpacaMonitors = Object.values(config.alpaca_monitors || {});

    const haMonitors = Object.values(config.home_assistant_monitors || {});

    if (mqttMonitors.length + alpacaMonitors.length + haMonitors.length === 0) {
        return emptyHtml('No monitors available. Create one under Data Sources first.');
    }

    const section = (title, monitors) => monitors.length === 0 ? '' :
        `<div class="list-title">${title}</div>` +
        monitors.map(m => `<label>
                <input type="checkbox" class="${checkboxClass}" value="${escapeHtml(m.id)}">
                <span>${escapeHtml(m.name)}<span class="muted">${escapeHtml(m.id)}</span></span>
            </label>`).join('');

    return section('MQTT Monitors', mqttMonitors) + section('Alpaca Monitors', alpacaMonitors) +
        section('Home Assistant Monitors', haMonitors);
}

function populateSwitchSources() {
    document.getElementById('switch-sources-container').innerHTML = monitorCheckListHtml('switch-source-checkbox');
}

function showAddSwitch() {
    if (!showForm('switch-form')) return;
    currentEditId = null;
    currentEditType = 'switch';
    document.getElementById('switch-form-title').textContent = 'Add Switch';
    document.getElementById('switch-id').value = '';
    document.getElementById('switch-id').disabled = false;
    document.getElementById('switch-name').value = '';
    document.getElementById('switch-description').value = '';
    document.getElementById('switch-logic').value = 'any';
    document.getElementById('switch-min-count').value = '2';
    document.getElementById('switch-min-count-group').style.display = 'none';
    document.getElementById('switch-timeout').value = '300';
    document.getElementById('switch-hold-time').value = '0';
    document.getElementById('switch-enabled').checked = true;

    // Add event listener for logic dropdown
    document.getElementById('switch-logic').onchange = toggleSwitchLogicOptions;

    populateSwitchSources();
}

function editSwitch(id) {
    if (!showForm('switch-form')) return;
    const sw = config.switches[id];
    if (!sw) return;

    currentEditId = id;
    currentEditType = 'switch';
    document.getElementById('switch-form-title').textContent = 'Edit Switch';
    document.getElementById('switch-id').value = sw.id;
    document.getElementById('switch-id').disabled = true;
    document.getElementById('switch-name').value = sw.name;
    document.getElementById('switch-description').value = sw.description || '';
    document.getElementById('switch-timeout').value = sw.timeout_seconds || 300;
    document.getElementById('switch-hold-time').value = sw.hold_time_seconds || 0;
    document.getElementById('switch-enabled').checked = sw.enabled !== false;

    // Set logic
    if (sw.logic === 'any' || sw.logic === 'all') {
        document.getElementById('switch-logic').value = sw.logic;
        document.getElementById('switch-min-count-group').style.display = 'none';
    } else if (sw.logic && sw.logic.min_of) {
        document.getElementById('switch-logic').value = 'min_of';
        document.getElementById('switch-min-count').value = sw.logic.min_of.count;
        document.getElementById('switch-min-count-group').style.display = 'block';
    }

    // Add event listener for logic dropdown
    document.getElementById('switch-logic').onchange = toggleSwitchLogicOptions;

    populateSwitchSources();

    // Check the selected sources
    setTimeout(() => {
        const checkboxes = document.querySelectorAll('.switch-source-checkbox');
        checkboxes.forEach(cb => {
            cb.checked = sw.sources.includes(cb.value);
        });
    }, 0);
}

function cancelSwitch() {
    hideForm('switch-form');
    currentEditId = null;
    currentEditType = null;
}

function saveSwitch() {
    const id = document.getElementById('switch-id').value.trim();
    const name = document.getElementById('switch-name').value.trim();
    const description = document.getElementById('switch-description').value.trim();
    const logicType = document.getElementById('switch-logic').value;
    const minCount = parseInt(document.getElementById('switch-min-count').value);
    const timeout_seconds = parseInt(document.getElementById('switch-timeout').value);
    const hold_time_seconds = parseInt(document.getElementById('switch-hold-time').value);
    const enabled = document.getElementById('switch-enabled').checked;

    // Get selected sources
    const checkboxes = document.querySelectorAll('.switch-source-checkbox:checked');
    const sources = Array.from(checkboxes).map(cb => cb.value);

    if (!id || !name) {
        showNotification('Please fill in ID and Name', 'error');
        return;
    }

    if (sources.length === 0) {
        showNotification('Please select at least one source monitor', 'error');
        return;
    }

    // Check for duplicate ID when adding new
    if (!currentEditId && config.switches[id]) {
        showNotification('Switch ID already exists', 'error');
        return;
    }

    // Build logic object
    let logic;
    if (logicType === 'any' || logicType === 'all') {
        logic = logicType;
    } else if (logicType === 'min_of') {
        if (minCount < 1 || minCount > sources.length) {
            showNotification(`Minimum count must be between 1 and ${sources.length}`, 'error');
            return;
        }
        logic = { min_of: { count: minCount } };
    }

    config.switches = config.switches || {};
    config.switches[id] = {
        id,
        name,
        description: description || null,
        sources,
        logic,
        timeout_seconds,
        hold_time_seconds,
        enabled
    };

    return saveConfig().then(success => {
        if (success) {
            cancelSwitch();
            renderSwitches();
            showNotification('Switch saved. Click Reload to apply changes.', 'success');
        }
    });
}

function deleteSwitch(id) {
    if (!confirm(`Delete switch '${id}'?`)) return;

    delete config.switches[id];
    return saveConfig().then(success => {
        if (success) {
            renderSwitches();
            showNotification('Switch deleted. Click Reload to apply changes.', 'success');
        }
    });
}

// ============================================================================
// Monitor Groups
// ============================================================================

function renderMonitorGroups() {
    const container = document.getElementById('monitor-groups-list');
    const groups = Object.values(config.monitor_groups || {});

    if (groups.length === 0) {
        container.innerHTML = emptyHtml('No safety groups configured. Create groups to combine monitors with their own safety logic.');
        return;
    }

    container.innerHTML = '<table class="wide"><tr><th>Group</th><th>Logic</th><th class="num">Members</th><th>State</th><th></th></tr>' +
        groups.map(group => {
            let logicText = '';
            if (group.logic === 'any') {
                logicText = 'ANY (unsafe if any)';
            } else if (group.logic === 'all') {
                logicText = 'ALL (unsafe if all)';
            } else if (group.logic && group.logic.min_of) {
                logicText = `MIN ${group.logic.min_of.count} of ${group.members.length}`;
            }
            const id = escapeHtml(group.id);
            return `<tr${group.enabled ? '' : ' class="off"'}>
                <td>${escapeHtml(group.name)}<span class="sub">${id}</span></td>
                <td class="nowrap">${logicText}</td>
                <td class="num">${group.members.length}</td>
                <td class="nowrap">${enabledHtml(group.enabled)}</td>
                <td class="actions">
                    <button class="tbtn small" onclick="editMonitorGroup('${id}')">Edit</button>
                    <button class="tbtn small danger" onclick="deleteMonitorGroup('${id}')">Delete</button>
                </td>
            </tr>`;
        }).join('') + '</table>';
}

function toggleGroupLogicOptions() {
    const logic = document.getElementById('group-logic').value;
    document.getElementById('group-min-count-group').style.display = logic === 'min_of' ? 'block' : 'none';
}

function populateGroupMembers() {
    document.getElementById('group-members-container').innerHTML = monitorCheckListHtml('group-member-checkbox');
}

function showAddMonitorGroup() {
    if (!showForm('monitor-group-form')) return;
    currentEditId = null;
    currentEditType = 'monitor-group';
    document.getElementById('monitor-group-form-title').textContent = 'Add Safety Group';
    document.getElementById('group-id').value = '';
    document.getElementById('group-id').disabled = false;
    document.getElementById('group-name').value = '';
    document.getElementById('group-description').value = '';
    document.getElementById('group-logic').value = 'any';
    document.getElementById('group-min-count').value = '2';
    document.getElementById('group-min-count-group').style.display = 'none';
    document.getElementById('group-enabled').checked = true;

    populateGroupMembers();
}

function editMonitorGroup(id) {
    if (!showForm('monitor-group-form')) return;
    const group = config.monitor_groups[id];
    if (!group) return;

    currentEditId = id;
    currentEditType = 'monitor-group';
    document.getElementById('monitor-group-form-title').textContent = 'Edit Safety Group';
    document.getElementById('group-id').value = group.id;
    document.getElementById('group-id').disabled = true;
    document.getElementById('group-name').value = group.name;
    document.getElementById('group-description').value = group.description || '';
    document.getElementById('group-enabled').checked = group.enabled !== false;

    // Set logic
    if (group.logic === 'any' || group.logic === 'all') {
        document.getElementById('group-logic').value = group.logic;
        document.getElementById('group-min-count-group').style.display = 'none';
    } else if (group.logic && group.logic.min_of) {
        document.getElementById('group-logic').value = 'min_of';
        document.getElementById('group-min-count').value = group.logic.min_of.count;
        document.getElementById('group-min-count-group').style.display = 'block';
    }

    populateGroupMembers();

    // Check the selected members
    setTimeout(() => {
        const checkboxes = document.querySelectorAll('.group-member-checkbox');
        checkboxes.forEach(cb => {
            cb.checked = group.members.includes(cb.value);
        });
    }, 0);
}

function cancelMonitorGroup() {
    hideForm('monitor-group-form');
    currentEditId = null;
    currentEditType = null;
}

function saveMonitorGroup() {
    const id = document.getElementById('group-id').value.trim();
    const name = document.getElementById('group-name').value.trim();
    const description = document.getElementById('group-description').value.trim();
    const logicType = document.getElementById('group-logic').value;
    const minCount = parseInt(document.getElementById('group-min-count').value);
    const enabled = document.getElementById('group-enabled').checked;

    // Get selected members
    const checkboxes = document.querySelectorAll('.group-member-checkbox:checked');
    const members = Array.from(checkboxes).map(cb => cb.value);

    if (!id || !name) {
        showNotification('Please fill in ID and Name', 'error');
        return;
    }

    if (members.length === 0) {
        showNotification('Please select at least one member monitor', 'error');
        return;
    }

    // Check for duplicate ID when adding new
    if (!currentEditId && config.monitor_groups[id]) {
        showNotification('Group ID already exists', 'error');
        return;
    }

    // Build logic object
    let logic;
    if (logicType === 'any' || logicType === 'all') {
        logic = logicType;
    } else if (logicType === 'min_of') {
        if (minCount < 1 || minCount > members.length) {
            showNotification(`Minimum count must be between 1 and ${members.length}`, 'error');
            return;
        }
        logic = { min_of: { count: minCount } };
    }

    config.monitor_groups = config.monitor_groups || {};
    config.monitor_groups[id] = {
        id,
        name,
        description: description || null,
        members,
        logic,
        enabled
    };

    return saveConfig().then(success => {
        if (success) {
            cancelMonitorGroup();
            renderMonitorGroups();
            showNotification('Safety group saved.', 'success');
        }
    });
}

function deleteMonitorGroup(id) {
    if (!confirm(`Delete safety group '${id}'?`)) return;

    delete config.monitor_groups[id];
    return saveConfig().then(success => {
        if (success) {
            renderMonitorGroups();
            showNotification('Safety group deleted.', 'success');
        }
    });
}

// ============================================================================
// Alpaca Discovery
// ============================================================================

// One Alpaca server: its devices, each with an "Add as Monitor" button
function discoveredServerHtml(server) {
    const host = escapeHtml(server.host);
    const rows = server.devices.map(d => `<tr>
            <td>${escapeHtml(d.device_name)}</td>
            <td>${escapeHtml(d.device_type)}</td>
            <td class="num">${d.device_number}</td>
            <td class="actions"><button class="tbtn small" onclick="addDiscoveredDevice('${host}', ${server.port}, '${escapeHtml(d.device_type)}', ${d.device_number}, '${escapeHtml(d.device_name)}')">Add as Monitor</button></td>
        </tr>`).join('');
    return `<div class="block-head"><strong>${host}:${server.port}</strong></div>` +
        (server.devices.length > 0
            ? `<table><tr><th>Device</th><th>Type</th><th class="num">#</th><th></th></tr>${rows}</table>`
            : emptyHtml('No devices reported'));
}

async function scanForDevices() {
    const statusEl = document.getElementById('discovery-status');
    const container = document.getElementById('discovered-devices-list');

    statusEl.textContent = 'Scanning...';
    container.innerHTML = emptyHtml('Scanning network for Alpaca devices...');

    try {
        const response = await fetch('/api/discovery/scan');
        const devices = await response.json();

        statusEl.textContent = `Found ${devices.length} server(s)`;

        if (devices.length === 0) {
            container.innerHTML = emptyHtml('No Alpaca devices found on the network. Make sure your devices are powered on and connected.');
            return;
        }

        container.innerHTML = devices.map(discoveredServerHtml).join('');
    } catch (error) {
        statusEl.textContent = 'Scan failed';
        container.innerHTML = `<p class="err">Failed to scan: ${escapeHtml(error.message)}</p>`;
        console.error('Discovery scan failed:', error);
    }
}

async function probeHost() {
    const host = document.getElementById('probe-host').value.trim();
    const port = parseInt(document.getElementById('probe-port').value);
    const resultEl = document.getElementById('probe-result');

    if (!host || !port) {
        showNotification('Please enter host and port', 'error');
        return;
    }

    resultEl.innerHTML = emptyHtml('Probing...');

    try {
        const response = await fetch('/api/discovery/probe', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ host, port })
        });

        if (!response.ok) {
            resultEl.innerHTML = `<p class="err">No Alpaca server found at ${escapeHtml(host)}:${port}</p>`;
            return;
        }

        resultEl.innerHTML = discoveredServerHtml(await response.json());
    } catch (error) {
        resultEl.innerHTML = `<p class="err">Probe failed: ${escapeHtml(error.message)}</p>`;
        console.error('Probe failed:', error);
    }
}

function addDiscoveredDevice(host, port, deviceType, deviceNumber, deviceName) {
    if (!showForm('alpaca-monitor-form')) return;
    const name = `${deviceName} (${host})`;

    // Pre-fill the Alpaca monitor form
    currentEditId = null;
    currentEditType = 'alpaca-monitor';
    document.getElementById('alpaca-monitor-id').disabled = false;
    document.getElementById('alpaca-monitor-name').value = name;
    document.getElementById('alpaca-monitor-host').value = host;
    document.getElementById('alpaca-monitor-port').value = port;
    document.getElementById('alpaca-monitor-device-type').value = deviceType.toLowerCase();
    document.getElementById('alpaca-monitor-device-number').value = deviceNumber;

    // Set sensible defaults based on device type
    if (deviceType.toLowerCase() === 'safetymonitor') {
        document.getElementById('alpaca-monitor-property').value = 'issafe';
        document.getElementById('alpaca-monitor-threshold').value = '1';
        document.getElementById('alpaca-monitor-operator').value = 'equal';
        document.getElementById('alpaca-monitor-safe-when-true').checked = true;
    } else {
        document.getElementById('alpaca-monitor-property').value = '';
        document.getElementById('alpaca-monitor-threshold').value = '';
    }

    document.getElementById('alpaca-monitor-timeout').value = '300';
    document.getElementById('alpaca-monitor-hold-time').value = '0';
    document.getElementById('alpaca-monitor-include-in-safety').checked = true;
    // Generated from the device; kept in step with the chosen switch until edited by hand
    const idField = document.getElementById('alpaca-monitor-id');
    idField.dataset.auto = '1';
    idField.value = alpacaAutoMonitorId();
    alpacaDeviceTypeChanged(0);   // switches: list them and fill in the condition

    // Switch to the Alpaca Monitors tab
    switchTab('alpaca-monitors');
    showNotification('Device added to form. Please review settings and click Save.', 'success');
}
