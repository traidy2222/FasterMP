local budget, running, resume, yield = db._budget, coroutine.running, coroutine.resume, coroutine.yield
db._budget = nil
local managed = setmetatable({}, {__mode="k"})
function db.thread(f)
    local co = coroutine.create(f)
    managed[co] = true
    local ok, reason = resume(co)
    if not ok then error(reason) end
end
local function park()
    local co = running()
    assert(co and managed[co], "db.await requires db.thread or a server script thread")
    return function(...)
        local ok, reason = resume(co,...)
        if not ok then error(reason) end
    end, nil
end
db._scheduler = function(f) park=f end
for _, name in {"all","one","scalar","run","insert","transaction","mysql_run","mysql_insert","mysql_scalar","mysql_one","mysql_query","mysql_prepare","mysql_rawExecute","mysql_transaction"} do
    local call = db[name]
    local function await(sql,params)
        local wake,token = park()
        local immediate = true
        local finished,result,reason = false,nil,nil
        local restore
        call(sql,params,function(v,e)
            if finished then return end
            finished,result,reason = true,v,e
            if not immediate then restore(); wake(v,e) end
        end)
        if finished then return result,reason end
        restore=budget()
        immediate=false
        return yield(token)
    end
    db[name]=setmetatable({await=await},{__call=function(_,sql,p,cb)
        if type(p)=="function" then return call(sql,p) end
        return call(sql,p,cb or function(_,e) if e then print(e) end end)
    end})
end
