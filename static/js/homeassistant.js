// Data Sources > Home Assistant: the connection card, monitors and entity picker.
// The access token is write-only: the server only says whether one is saved.

let haConnection = { url: null, token_set: false };
let haEntities = [];

function haField(name) {
    return document.getElementById(`ha-monitor-${name}`);
}

async function haRequest(path, method, body) {
    const response = await fetch(path, {
        method,
        headers: { 'Content-Type': 'application/json' },
        body: body === undefined ? undefined : JSON.stringify(body)
    });
    if (!response.ok) throw new Error((await response.text()) || `HTTP ${response.status}`);
    return response;
}

// --- Connection ---

async function loadHaConnection() {
    try {
        haConnection = await (await haRequest('/api/homeassistant', 'GET')).json();
    } catch (error) {
        console.error('Failed to load the Home Assistant connection:', error);
    }
}

function renderHaConnection() {
    document.getElementById('ha-url').value = haConnection.url || '';
    const token = document.getElementById('ha-token');
    token.value = '';
    token.placeholder = haConnection.token_set ? 'Saved. Leave blank to keep it' : 'Paste a long-lived access token';
    document.getElementById('ha-remove-btn').hidden = !haConnection.token_set;
    document.getElementById('ha-add-monitor-btn').disabled = !haConnection.token_set;
    renderHaMonitors();  // its empty text depends on the connection
}

function haConnectionInput() {
    return {
        url: document.getElementById('ha-url').value.trim(),
        token: document.getElementById('ha-token').value.trim()
    };
}

function showHaResult(color, text) {
    document.getElementById('ha-connection-result').innerHTML = stateHtml(color, escapeHtml(text));
}

async function testHaConnection() {
    showHaResult('orange', 'Connecting...');
    try {
        haEntities = await (await haRequest('/api/homeassistant/entities', 'POST', haConnectionInput())).json();
        showHaResult('green', `Connected: ${haEntities.length} numeric entities available`);
        return true;
    } catch (error) {
        showHaResult('red', error.message);
        return false;
    }
}

async function saveHaConnection() {
    try {
        await haRequest('/api/homeassistant', 'PUT', haConnectionInput());
    } catch (error) {
        showNotification(`Failed to save: ${error.message}`, 'error');
        return;
    }
    markFormClean('ha-connection');
    await loadHaConnection();
    renderHaConnection();
    showNotification('Home Assistant connection saved', 'success');
    await testHaConnection();
}

async function removeHaConnection() {
    if (!confirm('Remove the Home Assistant connection and its access token?')) return;
    try {
        await haRequest('/api/homeassistant', 'DELETE');
    } catch (error) {
        showNotification(error.message, 'error');
        return;
    }
    haEntities = [];
    markFormClean('ha-connection');
    document.getElementById('ha-connection-result').textContent = '';
    await loadHaConnection();
    renderHaConnection();
}

// --- Monitors ---

function renderHaMonitors() {
    const container = document.getElementById('ha-monitors-list');
    const monitors = Object.values(config.home_assistant_monitors || {});

    if (monitors.length === 0) {
        container.innerHTML = emptyHtml(haConnection.token_set
            ? 'No Home Assistant monitors configured'
            : 'Save the Home Assistant connection below, then add monitors.');
        return;
    }

    container.innerHTML = '<table class="wide"><tr><th>Monitor</th><th>Entity</th><th>Condition</th><th>State</th><th></th></tr>' +
        monitors.map(monitor => {
            const id = escapeHtml(monitor.id);
            return `<tr${monitor.enabled === false ? ' class="off"' : ''}>
                <td>${escapeHtml(monitor.name)}<span class="sub">${id}</span></td>
                <td class="mono">${escapeHtml(monitor.entity_id)}${monitor.attribute ? `<span class="sub">${escapeHtml(monitor.attribute)}</span>` : ''}</td>
                <td class="nowrap">${conditionText(monitor)}</td>
                <td class="nowrap">${monitorConfigStateHtml(monitor)}</td>
                <td class="actions">
                    <button class="tbtn small" onclick="editHaMonitor('${id}')">Edit</button>
                    <button class="tbtn small danger" onclick="deleteHaMonitor('${id}')">Delete</button>
                </td>
            </tr>`;
        }).join('') + '</table>';
}

function openHaMonitorForm(id, monitor) {
    if (!showForm('ha-monitor-form')) return;
    currentEditId = id;
    currentEditType = 'ha-monitor';
    haField('id').value = monitor.id;
    haField('id').disabled = id !== null; // Can't change ID when editing
    haField('name').value = monitor.name;
    haField('entity').value = monitor.entity_id;
    haField('attribute').value = monitor.attribute || '';
    haField('threshold').value = monitor.threshold;
    haField('operator').value = monitor.operator;
    haField('safe-when-true').checked = monitor.safe_when_true;
    haField('timeout').value = monitor.timeout_seconds;
    haField('hold-time').value = monitor.hold_time_seconds;
    haField('reported-time').checked = monitor.use_reported_time;
    haField('include-in-safety').checked = monitor.include_in_safety;
    loadHaEntities();
}

function showAddHaMonitor() {
    openHaMonitorForm(null, {
        id: '', name: '', entity_id: '', threshold: '', operator: 'greaterthan', safe_when_true: true,
        timeout_seconds: 300, hold_time_seconds: 0, use_reported_time: true, include_in_safety: true
    });
}

function editHaMonitor(id) {
    const monitor = config.home_assistant_monitors[id];
    if (monitor) openHaMonitorForm(id, monitor);
}

function cancelHaMonitor() {
    hideForm('ha-monitor-form');
    currentEditId = null;
    currentEditType = null;
}

// Fill the entity picker from Home Assistant, with current values
async function loadHaEntities() {
    const info = haField('entity-info');
    info.textContent = 'Reading entities from Home Assistant...';
    try {
        haEntities = await (await haRequest('/api/homeassistant/entities', 'POST', { url: haConnection.url || '' })).json();
    } catch (error) {
        info.textContent = `Couldn't list the entities (${error.message}). You can still type an entity ID.`;
        return;
    }
    document.getElementById('ha-entities').innerHTML = haEntities.map(e =>
        `<option value="${escapeHtml(e.entity_id)}">${escapeHtml(`${e.name}: ${haValueText(e)}`)}</option>`).join('');
    showHaEntity();
}

function haValueText(entity) {
    return entity.unit ? `${entity.value} ${entity.unit}` : `${entity.value}`;
}

function showHaEntity() {
    const id = haField('entity').value.trim();
    const entity = haEntities.find(e => e.entity_id === id);
    const info = haField('entity-info');
    if (entity) {
        info.textContent = `${entity.name}: ${haValueText(entity)}, reported ${agoText(entity.last_reported)}`;
    } else if (id) {
        info.textContent = 'Not in the list of entities with a numeric state. Check the ID, or set an attribute to read.';
    } else {
        info.textContent = `Type part of a name or ID to search ${haEntities.length} numeric entities.`;
    }
    return entity;
}

// Picking an entity for a new monitor fills in an empty name and ID
function haEntityPicked() {
    const entity = showHaEntity();
    if (!entity || currentEditId) return;
    if (!haField('name').value.trim()) haField('name').value = entity.name;
    if (!haField('id').value.trim()) haField('id').value = entity.entity_id.split('.')[1].replace(/_/g, '-');
}

async function saveHaMonitor() {
    const id = haField('id').value.trim();
    const monitor = {
        id,
        name: haField('name').value.trim(),
        entity_id: haField('entity').value.trim(),
        attribute: haField('attribute').value.trim() || null,
        threshold: parseFloat(haField('threshold').value),
        operator: haField('operator').value,
        safe_when_true: haField('safe-when-true').checked,
        timeout_seconds: parseInt(haField('timeout').value),
        use_reported_time: haField('reported-time').checked,
        hold_time_seconds: parseInt(haField('hold-time').value),
        enabled: currentEditId ? config.home_assistant_monitors[currentEditId].enabled : true,
        include_in_safety: haField('include-in-safety').checked
    };

    if (!id || !monitor.name || !monitor.entity_id || isNaN(monitor.threshold) ||
        isNaN(monitor.timeout_seconds) || !(monitor.hold_time_seconds >= 0)) {
        showNotification('Please fill in all required fields', 'error');
        return;
    }
    if (!currentEditId && [config.mqtt_monitors, config.alpaca_monitors, config.home_assistant_monitors].some(m => m[id])) {
        showNotification('Monitor ID already exists', 'error');
        return;
    }

    const previous = config.home_assistant_monitors[id];
    config.home_assistant_monitors[id] = monitor;
    if (await saveConfig()) {
        cancelHaMonitor();
    } else if (previous) {
        config.home_assistant_monitors[id] = previous;
    } else {
        delete config.home_assistant_monitors[id];
    }
    renderHaMonitors();
}

async function deleteHaMonitor(id) {
    if (!confirm(`Delete Home Assistant monitor '${id}'?`)) return;
    const previous = config.home_assistant_monitors[id];
    delete config.home_assistant_monitors[id];
    if (!(await saveConfig())) config.home_assistant_monitors[id] = previous;  // e.g. a group still uses it
    renderHaMonitors();
}
