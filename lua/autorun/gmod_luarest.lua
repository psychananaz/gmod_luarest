if SERVER then
    AddCSLuaFile()
end

require("gmod_luarest")

-- Code sent over the bridge registers what outlives its call here, grouped by task, so one
-- cleanup call can undo a whole task.
RAPI = RAPI or { tasks = {} }

local function task(name)
    assert(isstring(name) and name:match("^[%w_]+$"), "task names may only use letters, digits and underscores")
    local entry = RAPI.tasks[name]
    if not entry then
        entry = { hooks = {}, timers = {}, entities = {}, state = {} }
        RAPI.tasks[name] = entry
    end
    return entry
end

function RAPI.ply()
    if CLIENT then
        return LocalPlayer()
    end
    return player.GetHumans()[1]
end

function RAPI.state(name)
    return task(name).state
end

function RAPI.hook(name, event, fn)
    local id = "RAPI_" .. name .. "_" .. event:lower()
    hook.Add(event, id, fn)
    task(name).hooks[id] = event
    return id
end

function RAPI.timer(name, purpose, delay, repetitions, fn)
    local id = "RAPI_" .. name .. "_" .. purpose
    timer.Create(id, delay, repetitions, fn)
    task(name).timers[id] = true
    return id
end

function RAPI.track(name, ent)
    table.insert(task(name).entities, ent)
    return ent
end

-- Returns JSON describing this realm, for the /snapshot endpoint.
function RAPI.snapshot()
    local p = RAPI.ply()
    local t = { RAPI_tasks = table.GetKeys(RAPI.tasks) }

    if SERVER then
        t.map = game.GetMap()
        t.gamemode = engine.ActiveGamemode()
        t.players = player.GetCount()
        t.entities = #ents.GetAll()
        t.props = #ents.FindByClass("prop_*")
        t.npcs = #ents.FindByClass("npc_*")
        if IsValid(p) then
            local weapon = p:GetActiveWeapon()
            local tr = p:GetEyeTrace()
            t.player = {
                name = p:Nick(),
                alive = p:Alive(),
                health = p:Health(),
                armor = p:Armor(),
                pos = tostring(p:GetPos()),
                eye_angles = tostring(p:EyeAngles()),
                weapon = IsValid(weapon) and weapon:GetClass() or "none",
                aim_pos = tostring(tr.HitPos),
                looking_at = IsValid(tr.Entity) and (tr.Entity:GetClass() .. " #" .. tr.Entity:EntIndex()) or
                    (tr.HitWorld and "world" or "nothing"),
            }
        end
    else
        t.fov = IsValid(p) and p:GetFOV() or nil
        t.resolution = ScrW() .. "x" .. ScrH()
        t.game_menu_open = gui.IsGameUIVisible()
        t.cursor_visible = vgui.CursorVisible()
    end

    return util.TableToJSON(t)
end

local function removeTask(name, entry, counts)
    for id, event in pairs(entry.hooks) do
        hook.Remove(event, id)
        counts.hooks = counts.hooks + 1
    end
    for id in pairs(entry.timers) do
        if timer.Exists(id) then
            counts.timers = counts.timers + 1
        end
        timer.Remove(id)
    end
    for _, ent in ipairs(entry.entities) do
        if IsValid(ent) then
            ent:Remove()
            counts.entities = counts.entities + 1
        end
    end
    RAPI.tasks[name] = nil
    counts.tasks = counts.tasks + 1
end

-- With no name, also removes RAPI_ hooks added without RAPI.hook.
function RAPI.cleanup(name)
    local counts = { tasks = 0, hooks = 0, timers = 0, entities = 0 }
    if name then
        if RAPI.tasks[name] then
            removeTask(name, RAPI.tasks[name], counts)
        end
    else
        for taskName, entry in pairs(RAPI.tasks) do
            removeTask(taskName, entry, counts)
        end
        for event, hooks in pairs(hook.GetTable()) do
            for id in pairs(hooks) do
                if isstring(id) and id:StartWith("RAPI_") then
                    hook.Remove(event, id)
                    counts.hooks = counts.hooks + 1
                end
            end
        end
    end
    return string.format("removed %d tasks, %d hooks, %d timers, %d entities", counts.tasks, counts.hooks, counts.timers,
        counts.entities)
end
