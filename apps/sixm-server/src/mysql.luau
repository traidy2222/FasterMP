-- Server compatibility names, no external resource or service.
local api, holder = {Async={},Sync={}}, {}
local function ready(f)
    assert(type(f)=="function","expected callback")
    CreateThread(f)
end
api.ready=ready
local function dispatch(fn,await,sql,params,cb)
    if type(params)=="function" then cb,params=params,nil end
    if await then return fn.await(sql,params) end
    fn(sql,params,cb or function(_,e) if e then print(e) end end)
end
local function wrap(name,op)
    local fn=db["mysql_"..op]
    local function go(wait,sql,p,cb)
        if name=="transaction" and type(p)=="table" and type(sql)=="table" then
            local list={}
            for i,s in pairs(sql) do
                list[i]=if type(s)=="string" then {query=s,values=p} else s
            end
            sql,p=list,nil
        end
        if (name=="rawExecute" or name=="prepare") and type(p)=="table" and type(p[1])=="table" then
            if #p>64 or not next(p) then
                print("database: invalid parameter batches", if type(sql)=="string" then string.sub(sql,1,80) else "")
                if type(cb)=="function" then cb(nil,"invalid parameter batches") end
                return nil,"invalid parameter batches"
            end
            local result={}
            if wait then
                for i=1,#p do
                    local v,e=fn.await(sql,p[i])
                    if e then return nil,e end
                    result[i]=v
                end
                return result
            end
            local function issue(i)
                if i>#p then if cb then cb(result) end; return end
                fn(sql,p[i],function(v,e)
                    if e then if cb then cb(nil,e) end; return end
                    result[i]=v
                    issue(i+1)
                end)
            end
            issue(1)
            return
        end
        return dispatch(fn,wait,sql,p,cb)
    end
    api[name]=setmetatable({await=function(...) return go(true,...) end},
        {__call=function(_,...) return go(false,...) end})
    holder[name]=function(_,...) return go(false,...) end
    holder[name.."_async"]=function(_,...) return go(true,...) end
end
for name,op in {execute="query",query="query",single="one",scalar="scalar",insert="insert",update="run",prepare="prepare",rawExecute="rawExecute",transaction="transaction"} do
    wrap(name,op)
end
for alias,name in {fetchAll="query",fetchScalar="scalar",execute="update",insert="insert",transaction="transaction"} do
    api.Async[alias]=api[name]
    api.Sync[alias]=api[name].await
end
MySQL=api
if exports then rawset(exports,"oxmysql",holder) end
