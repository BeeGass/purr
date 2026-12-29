-- Only the configured site script is compiled. Questions arrive as Lua values.
local kind, path, source = ...
local null = {}
local function quote(value)
    local encoded = value:gsub('[%z\1-\31\\"]', function(ch)
        if ch == '"' or ch == '\\' then return '\\' .. ch end
        return ('\\u%04x'):format(ch:byte())
    end)
    return '"' .. encoded .. '"'
end

-- Changes and options are objects with string keys. Unset fields need JSON null,
-- distinct from omitting a field or returning an empty string.
local function json(value, depth)
    if value == null then return "null" end
    if type(value) == "string" then return quote(value) end
    if type(value) == "number" or type(value) == "boolean" then return tostring(value) end
    assert(type(value) == "table" and (depth or 0) < 4, "invalid value in reply")
    local fields = {}
    for key, v in pairs(value) do
        assert(type(key) == "string", "an option needs a name")
        fields[#fields + 1] = quote(key) .. ":" .. json(v, (depth or 0) + 1)
    end
    table.sort(fields)
    return "{" .. table.concat(fields, ",") .. "}"
end

local messages = {}
local function message(format, ...)
    local s = tostring(format)
    if select("#", ...) ~= 0 then s = string.format(s, ...) end
    messages[#messages + 1] = s
end
local function log(format, ...)
    local s = tostring(format)
    if select("#", ...) ~= 0 then s = string.format(s, ...) end
    io.stderr:write(s, "\n")
end

local slurm = {
    SUCCESS = 0, ERROR = -1, FAILURE = -1,
    NO_VAL = 4294967294, NO_VAL16 = 65534, NO_VAL64 = -2,
    INFINITE = 4294967295, INFINITE16 = 65535, INFINITE64 = -1,
    log_user = message, user_msg = message, json_cli_options = json,
}
for _, level in ipairs({"error", "info", "warn", "verbose", "debug", "debug2",
                        "debug3", "debug4", "debug5"}) do
    slurm["log_" .. level] = log
end

-- The helper owns the protocol streams. Do not expose them to a site script.
local site = {
    slurm = slurm, print = function(...) log(table.concat({...}, "\t")) end,
    assert = assert, error = error, ipairs = ipairs, next = next, pairs = pairs,
    pcall = pcall, select = select, tonumber = tonumber, tostring = tostring,
    type = type, xpcall = xpcall, math = math, string = string, table = table,
    utf8 = utf8, _VERSION = _VERSION,
    os = {date = os.date, time = os.time, clock = os.clock, difftime = os.difftime,
          getenv = os.getenv},
}
site._G = site
local init = assert(load(source, "@" .. path, "t", site))
local status = init()
assert(status == nil or status == 0, "policy initialization failed")

local function minutes(s)
    if s == nil then return slurm.NO_VAL end
    if s == "unlimited" then return slurm.INFINITE end
    return math.ceil(s / 60)
end

local function partitions(list)
    local by_name = {}
    for _, p in ipairs(list) do
        p.flag_default = p.default and 1 or 0
        p.max_time, p.default_time = minutes(p.max_time_s), minutes(p.default_time_s)
        p.def_mem_per_cpu, p.def_mem_per_node = p.def_mem_per_cpu_mib, p.def_mem_per_node_mib
        by_name[p.name] = p
    end
    return setmetatable(list, {__index = by_name})
end

local fields = {
    account = "account", qos = "qos", partition = "partition", name = "name",
    comment = "comment", reservation = "reservation", dependency = "dependency",
    array_inx = "array", features = "constraint", req_nodes = "nodelist",
    exc_nodes = "exclude", work_dir = "cwd", std_in = "stdin", std_out = "stdout",
    std_err = "stderr", num_tasks = "ntasks", ntasks_per_node = "ntasks_per_node",
    min_nodes = "min_nodes", max_nodes = "max_nodes", cpus_per_task = "cpus_per_task",
    min_mem_per_node = "mem_mib", min_mem_per_cpu = "mem_per_cpu_mib",
    min_mem_per_gpu = "mem_per_gpu_mib", time_limit = "time_limit_s",
    begin_time = "begin", nice = "nice", requeue = "requeue", hold = "hold",
    script = "script", priority = "priority",
    array_task_throttle = "array_throttle",
}
local defaults = {
    min_nodes = slurm.NO_VAL, max_nodes = slurm.NO_VAL, num_tasks = slurm.NO_VAL,
    cpus_per_task = slurm.NO_VAL16, ntasks_per_node = slurm.NO_VAL16,
    min_mem_per_node = slurm.NO_VAL64, min_mem_per_cpu = slurm.NO_VAL64,
    min_mem_per_gpu = slurm.NO_VAL64, time_limit = slurm.NO_VAL,
    requeue = slurm.NO_VAL16, priority = slurm.NO_VAL, begin_time = 0,
}
local function describe(job, changes, submit)
    local d = {}
    for key, field in pairs(fields) do
        local value = job[field]
        if key == "time_limit" then value = minutes(value)
        elseif type(value) == "boolean" then value = value and 1 or 0
        elseif type(value) == "table" then value = table.concat(value, ",")
        elseif submit and value == "" then value = nil end
        if value == nil then value = defaults[key] end
        d[key] = value
    end
    d.job_id, d.user_id, d.group_id = job.id, job.uid, job.gid
    d.user_name, d.job_state = job.user, job.state
    d.licenses = job.licenses
    local resources = {node = {}, job = {}, task = {}}
    for _, request in ipairs(job.gres or {}) do
        local group = resources[request.per]
        local model = request.type and (":" .. request.type) or ""
        group[#group + 1] = request.name .. model .. ":" .. request.count
    end
    for per, list in pairs(resources) do
        if #list > 0 then d["tres_per_" .. per] = "gres/" .. table.concat(list, ",gres/") end
    end
    if #resources.node > 0 then d.gres = table.concat(resources.node, ",") end
    d.argv, d.submit_line, d.submit_host = job.argv, job.submit_line, job.submit_host
    if not changes then return d end
    local view = setmetatable({}, {
        __index = d,
        __pairs = function() return next, d, nil end,
        __newindex = function(_, key, value)
            local field = assert(fields[key], "cannot set job field " .. tostring(key))
            d[key] = value
            if value == nil or value == defaults[key] then value = null
            elseif key == "time_limit" then
                value = value == slurm.INFINITE and "unlimited" or assert(tonumber(value)) * 60
            elseif key == "requeue" or key == "hold" then
                assert(value == true or value == false or value == 0 or value == 1, "invalid flag")
                value = value == 1 or value == true
            elseif submit and value == "" then value = null end
            changes[field] = value
        end,
    })
    return view, d
end

local function controller(q, changes, env)
    local parts = partitions(q.partitions or {})
    if q.hook == "modify" then
        local desc = describe(assert(q.changes), changes, false)
        local current = describe(assert(q.job))
        return site.slurm_job_modify(desc, current, parts, assert(q.uid))
    end
    local desc, data = describe(assert(q.job), changes, true)
    data.user_id, data.group_id, data.user_name = q.uid, q.gid, q.user
    data.script = q.script
    local old = {}
    if q.script then
        data.environment = {}
        for _, entry in ipairs(q.env or {}) do
            local name, value = entry:match("^([^=]+)=(.*)$")
            if name then old[name], data.environment[name] = value, value end
        end
    end
    local code = site.slurm_job_submit(desc, parts, assert(q.uid))
    if data.environment then
        for key, value in pairs(data.environment) do
            if old[key] ~= value then env[key] = value end
        end
        for key in pairs(old) do
            if data.environment[key] == nil then env[key] = null end
        end
    end
    return code
end

local function command(q, changes)
    local function callback(name)
        return assert(site["slurm_cli_filter_" .. name] or site["cli_filter_p_" .. name]
                      or site["cli_filter_" .. name], "missing cli_filter " .. name)
    end
    if q.hook == "cli_submitted" then
        callback("post_submit")(0, assert(q.job), q.step or slurm.NO_VAL)
        return slurm.SUCCESS
    end
    local options = q.options or {}
    local view = setmetatable({}, {
        __pairs = function() return next, options, nil end,
        __index = function(_, key)
            if key == "type" or key == "command" then return q.command end
            if key == "argv" then return q.argv end
            return options[key:gsub("_", "-")]
        end,
        __newindex = function(_, key, value)
            key = key:gsub("_", "-")
            options[key] = value
            if value == nil then value = null end
            changes[key] = value
        end,
    })
    if q.hook == "cli_defaults" then return callback("setup_defaults")(view, false) end
    return callback("pre_submit")(view, 0)
end

return function(q)
    messages = {}
    slurm.user_msg = message
    local changes, env, result = {}, {}, {}
    local apply = kind == "job_submit" and controller or command
    local code = apply(q, changes, env)
    if type(slurm.user_msg) == "string" then message(slurm.user_msg) end
    local said = table.concat(messages, "\n")
    if code ~= slurm.SUCCESS then
        result.refuse = said ~= "" and said or "site Lua policy refused the request"
    else
        if said ~= "" then result.message = said end
        if next(changes) then result.set = changes end
        if next(env) then result.env = env end
    end
    return json(result)
end
