-- Atomic GCRA for cthl's Store. Pair arithmetic preserves nanosecond quotas
-- without converting Unix nanoseconds to imprecise Lua doubles.
local q = cjson.decode(ARGV[1])
local function result(code, extra) local r=extra or {};r.code=code;return cjson.encode(r) end
if not string.find(redis.call('INFO','server'),'run_id:'..q.run_id,1,true) then return result('unavailable') end
if not string.find(redis.call('INFO','memory'),'maxmemory_policy:noeviction',1,true) then return result('unavailable') end
local t = redis.call('TIME')
local now={tonumber(t[1]),tonumber(t[2])*1000}
local function less(a,b) return a[1]<b[1] or (a[1]==b[1] and a[2]<b[2]) end
local function add(a,b)
  local ns=a[2]+b[2];return {a[1]+b[1]+math.floor(ns/1000000000),ns%1000000000}
end
local function sub(a,b)
  local ns=a[2]-b[2];return {a[1]-b[1]+math.floor(ns/1000000000),ns%1000000000}
end
local function micros(a) return a[1]*1000000+math.ceil(a[2]/1000) end
local function millis(a) return a[1]*1000+math.ceil(a[2]/1000000) end
local p=q.prefix..':throttle'
local key=p..':b:'..q.key
local ledger=p..':live'
local fence=p..':clock'
for _,v in ipairs({{key,'string'},{ledger,'zset'},{fence,'string'}}) do
  local kind=redis.call('TYPE',v[1]).ok
  if kind~='none' and kind~=v[2] then return result('corrupt') end
end
local raw=redis.call('GET',fence)
local previous=raw and cjson.decode(raw) or nil
if previous and less(now,previous.now) then return result('clock') end
if previous and previous.capacity~=q.capacity then return result('invalid') end
raw=redis.call('GET',key)
local bucket=raw and cjson.decode(raw) or nil
local policy=tostring(q.burst)..':'..tostring(q.interval[1])..':'..tostring(q.interval[2])
if bucket and not less(now,bucket.recovery) then bucket=nil end
if bucket and bucket.policy~=policy then return result('conflict') end
local now_us=micros(now)
if not bucket then
  redis.call('ZREMRANGEBYSCORE',ledger,'-inf',now_us)
  if redis.call('ZCARD',ledger)>=q.capacity then return result('capacity') end
  bucket={policy=policy,tat=now}
end
local earliest=sub(bucket.tat,q.tolerance)
if less(now,earliest) then
  local wait=sub(earliest,now)
  if previous then redis.call('SET',fence,cjson.encode({now=now,ceiling=previous.ceiling,capacity=q.capacity}),'PXAT',previous.ceiling) end
  return result('ok',{decision='denied',seconds=wait[1],nanos=wait[2]})
end
bucket.tat=add(less(bucket.tat,now) and now or bucket.tat,q.interval)
bucket.recovery=add(now,q.full)
local deadline=millis(bucket.recovery)
local ceiling=math.max(previous and previous.ceiling or 0,deadline)
redis.call('SET',key,cjson.encode(bucket),'PXAT',deadline)
redis.call('ZADD',ledger,micros(bucket.recovery),q.key)
redis.call('PEXPIREAT',ledger,ceiling)
redis.call('SET',fence,cjson.encode({now=now,ceiling=ceiling,capacity=q.capacity}),'PXAT',ceiling)
return result('ok',{decision='allowed'})
