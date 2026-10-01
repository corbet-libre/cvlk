-- Adapted from cfrm's atomic COMMIT/FETCH pattern: shared primary connection,
-- live-deadline reads and atomically maintained indexes. No SQLite authority.
local q = cjson.decode(ARGV[1])
local function result(code, extra)
  local r = extra or {}; r.code = code; return cjson.encode(r)
end
local info = redis.call('INFO', 'server')
if not string.find(info, 'run_id:' .. q.run_id, 1, true) then return result('unavailable') end
if not string.find(redis.call('INFO','memory'),'maxmemory_policy:noeviction',1,true) then return result('unavailable') end
local t = redis.call('TIME')
local server_now = tonumber(t[1])*1000 + math.floor(tonumber(t[2])/1000)
local now = math.max(q.now, server_now)
local p = q.prefix
local meta = KEYS[1]
local ledger = p .. ':live'
local function kind(key, expected)
  local actual = redis.call('TYPE', key).ok
  return actual == 'none' or actual == expected
end
if not kind(meta,'string') or not kind(ledger,'zset') then return result('corrupt') end
local raw = redis.call('GET',meta)
local old = raw and cjson.decode(raw) or nil
local config = cjson.encode(q.limits)
if old and old.config ~= config then return result('invalid') end
if old and q.now < old.clock then return result('clock') end
local ceiling = old and old.ceiling or 0
local function observe()
  -- Even the clock/config fence expires. Reading never extends retention.
  -- A caller clock can lead server TIME. Preserve its high-water mark until
  -- the original physical TTL, otherwise moving that clock back revives bodies.
  if ceiling > server_now then
    redis.call('SET',meta,cjson.encode({config=config,clock=q.now,ceiling=ceiling}),'PXAT',ceiling)
  end
end
local function pos(r) return string.format('%016.0f',r.deadline) .. ':' .. r.key end
local function expired(index)
  return redis.call('ZREMRANGEBYLEX',index,'-','[' .. string.format('%016.0f',now) .. ':~')
end
local function load(key)
  local name=p..':r:'..key
  if not kind(name,'string') then error('corrupt') end
  local body=redis.call('GET',name)
  if not body then return nil end
  if #body > q.limits.value_bytes*4 + (q.limits.indexes_per_record+2)*256+2048 then error('corrupt') end
  local r=cjson.decode(body)
  if type(r.key)~='string' or r.key~=key or type(r.deadline)~='number' or type(r.generation)~='string'
    or type(r.indexes)~='table' or type(r.revision)~='string' or type(r.body)~='string' then error('corrupt') end
  local inner=cjson.decode(r.body)
  if inner.key~=r.key or inner.generation~=r.generation or inner.deadline~=r.deadline
    or type(inner.revision)~='table' or #inner.revision~=16 or type(inner.indexes)~='table'
    or #inner.indexes~=#r.indexes then error('corrupt') end
  local revision='';for _,b in ipairs(inner.revision) do revision=revision..string.format('%02x',b) end
  if revision~=r.revision then error('corrupt') end
  for n,i in ipairs(inner.indexes) do if i~=r.indexes[n] then error('corrupt') end end
  if r.deadline<=now then return nil end
  return r
end
local function check_indexes(r)
  if not r then return true end
  if not kind(p..':g:'..r.generation,'zset') then return false end
  for _,i in ipairs(r.indexes) do if not kind(p..':i:'..i,'zset') then return false end end
  return true
end
local function remove(r)
  local position=pos(r)
  redis.call('DEL',p..':r:'..r.key)
  redis.call('ZREM',ledger,position)
  redis.call('ZREM',p..':g:'..r.generation,position)
  for _,i in ipairs(r.indexes) do redis.call('ZREM',p..':i:'..i,position) end
end
local function add(index,r)
  expired(index)
  redis.call('ZADD',index,0,pos(r))
  -- Max member deadline; no immortal index key or refresh beyond live members.
  local last=redis.call('ZRANGE',index,-1,-1)[1]
  redis.call('PEXPIREAT',index,tonumber(string.sub(last,1,16)))
end
local count=0
local items={}
if q.mode=='cas' then
  local current={}
  local inserts=0
  for n,r in ipairs(q.batch) do
    if r.deadline<=now then return result('expired') end
    if r.deadline-now>q.limits.ttl_ms then return result('invalid') end
    local existing=load(r.key)
    if (existing and existing.revision or cjson.null)~=r.expected then return result('conflict') end
    if not check_indexes(existing) or not check_indexes(r) then return result('corrupt') end
    current[n]=existing or false
    if not existing then inserts=inserts+1 end
  end
  expired(ledger)
  if redis.call('ZCARD',ledger)+inserts>q.limits.records then return result('capacity') end
  for n,r in ipairs(q.batch) do
    if current[n] then remove(current[n]) end
    r.expected=nil
    redis.call('SET',p..':r:'..r.key,cjson.encode(r),'PXAT',r.deadline)
    add(ledger,r);add(p..':g:'..r.generation,r)
    for _,i in ipairs(r.indexes) do add(p..':i:'..i,r) end
    ceiling=math.max(ceiling,r.deadline)
  end
elseif q.mode=='get' then
  local r=load(q.key)
  if r then items[pos(r)]=r.body end
elseif q.mode=='page' then
  if q.cursor_deadline<=now then return result('expired') end
  local index=p..':i:'..q.index
  if not kind(index,'zset') then return result('corrupt') end
  expired(index)
  local after=q.after=='' and '-' or '('..q.after
  local positions=redis.call('ZRANGEBYLEX',index,after,'+','LIMIT',0,q.limit)
  for _,position in ipairs(positions) do
    local r=load(string.sub(position,18))
    if not r or pos(r)~=position then return result('corrupt') end
    if r then
      local found=false;for _,i in ipairs(r.indexes) do if i==q.index then found=true end end
      if not found then return result('corrupt') end
      items[position]=r.body
    end
  end
elseif q.mode=='delete' then
  local index=p..':g:'..q.generation
  if not kind(index,'zset') then return result('corrupt') end
  expired(index)
  local positions=redis.call('ZRANGE',index,0,q.limits.records)
  if #positions>q.limits.records then return result('corrupt') end
  local records={}
  for _,position in ipairs(positions) do
    local r=load(string.sub(position,18))
    if r and r.generation==q.generation then
      if not check_indexes(r) then return result('corrupt') end
      table.insert(records,r)
    end
  end
  for _,r in ipairs(records) do remove(r);count=count+1 end
  redis.call('DEL',index)
elseif q.mode=='maintain' then
  count=expired(ledger)
else return result('invalid') end
observe()
return result('ok',{items=items,count=count,now=now})
