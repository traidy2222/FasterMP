--!strict
-- The time of day and the weather, for admins, from inside the game.
-- Both are the server's: every player sees the change, in every mode.

-- The clock's pace before `/time freeze`, for `/time run`.
local pace = 2000

local function tell(src: number, text: string)
	if src == 0 then
		print(text)
	else
		notice(src, text)
	end
end

local function clock(): string
	local w = world.get()
	return string.format("%02d:%02d%s", w.hour, w.minute, if w.minute_ms == 0 then ", and the clock is stopped" else "")
end

register_command("time", function(src, args)
	if not is_admin(src) then
		return tell(src, "Only an admin can change the time.")
	end
	local what = string.lower(args[1] or "")
	if what == "" then
		return tell(src, "It's " .. clock() .. ". Try /time 21:30, /time freeze or /time run")
	end
	local ok, why
	if what == "freeze" then
		local now_ms = world.get().minute_ms
		if now_ms ~= 0 then
			pace = now_ms
		end
		ok, why = world.set_minute_ms(0)
	elseif what == "run" then
		-- Already running: its pace stays.
		ok = world.get().minute_ms ~= 0
		if not ok then
			ok, why = world.set_minute_ms(pace)
		end
	else
		ok, why = world.set_time(what)
	end
	if not ok then
		return tell(src, "That didn't work: " .. tostring(why) .. ". Try /time 21:30")
	end
	print("time #" .. src .. ": " .. clock())
	if src ~= 0 then
		notice(src, "It's " .. clock() .. " now.")
	end
end, { restricted = true, help = "the time for everyone: /time 21:30, /time freeze, /time run", usage = "/time [hh:mm | freeze | run]",
	details = { "nothing: the time now", "hh:mm: set it, e.g. /time 21:30", "freeze: stop the clock; run: start it again" }, complete = { { "freeze", "run" } } })

register_command("weather", function(src, args)
	if not is_admin(src) then
		return tell(src, "Only an admin can change the weather.")
	end
	local name = string.lower(args[1] or "")
	local instant = string.lower(args[2] or "") == "now"
	if name == "" then
		local w = world.get()
		return tell(src, "The weather is " .. w.weather .. (if w.cycle then " and changes by itself" else "") .. ". Try /weather rain, /weather rain now or /weather cycle")
	end
	local ok, why = world.set_weather(name, instant)
	if not ok then
		return tell(src, "That didn't work: " .. tostring(why))
	end
	print("weather #" .. src .. ": " .. name)
	if src == 0 then
		return
	end
	if name == "cycle" then
		notice(src, "The weather changes by itself again.")
	elseif why == "queued" then
		notice(src, "Next weather: " .. name .. ", as soon as the current change is done.")
	elseif name == "none" then
		notice(src, "Every player has their own weather now.")
	else
		notice(src, "Weather: " .. name .. (if instant then "." else ", changing over half a minute."))
	end
end, { restricted = true, help = "the weather for everyone: /weather rain, /weather rain now, /weather cycle",
	usage = "/weather [name [now] | cycle | none]",
	details = { "nothing: the weather now", "name: sunny, clear, clouds, overcast, fog, drizzle, rain, thunder (or hurricane); changes over half a minute",
		"now: at once, e.g. /weather rain now", "cycle: it changes by itself; none: every player has their own" },
	-- The weathers the server knows (`world.set_weather`), then when.
	complete = {
		{ "sunny", "clear", "clouds", "overcast", "fog", "drizzle", "rain", "thunder", "hurricane", "cycle", "none" },
		{ "now" },
	} })
