-- TEST ONLY (knox-frontdoor): walks this client's player across the door's border line and back,
-- for the real-client border test (decision 26, step 2's last part). It is run once, in the
-- world, by the test driver; it does nothing on its own.
--
-- The walk is the game's own: one ISWalkToTimedAction (the action behind a click to walk, with
-- the game's pathfinding) per leg, so the client sends the same movement a player's would.
-- The line is x = 7400 with hysteresis 3 (layers.sh's defaults), so a switch comes past x = 7403
-- going east and before x = 7397 going west; the door allows one crossing per player per 2 s.
-- The legs go to x = 7412 and x = 7388 on y = 6017 (the cross runs' SpawnPoint is 7396,6017,0),
-- with a 5 s stand at each end. Four round trips: 8 crossings if every leg arrives.
--
-- Each leg prints lines to the client's console.txt, each ending " (t=<getTimestampMs()>)", since
-- that file has no clock of its own:
--   knox-walk: leg <i> of 8 to x=<x> started at x=<x0>
--   knox-walk: leg <i> of 8 arrived at x=<x>,y=<y> after <ms> ms
--   knox-walk: leg <i> of 8 FAILED at x=<x>,y=<y> after <ms> ms (<why>)
-- and at the end: knox-walk: done, <arrived> of 8 legs arrived
if KnoxWalk then return end
local Y, Z, STAND_MS, LEG_MAX_MS = 6017, 0, 5000, 60000
local LEGS = { 7412, 7388, 7412, 7388, 7412, 7388, 7412, 7388 }
KnoxWalk = { leg = 0, started = 0, standUntil = 0, walking = false, arrived = 0 }

local function say(s) print("knox-walk: " .. s .. " (t=" .. tostring(getTimestampMs()) .. ")") end

local function startLeg(p)
    KnoxWalk.leg = KnoxWalk.leg + 1
    local x = LEGS[KnoxWalk.leg]
    local sq = getCell():getGridSquare(x, Y, Z)
    KnoxWalk.started = getTimestampMs()
    if not sq then
        say(string.format("leg %d of %d FAILED at x=%.1f,y=%.1f after 0 ms (the square %d,%d is not loaded)", KnoxWalk.leg, #LEGS, p:getX(), p:getY(), x, Y))
        KnoxWalk.standUntil = KnoxWalk.started + STAND_MS
        return
    end
    say(string.format("leg %d of %d to x=%d started at x=%.1f", KnoxWalk.leg, #LEGS, x, p:getX()))
    ISTimedActionQueue.add(ISWalkToTimedAction:new(p, sq))
    KnoxWalk.walking = true
end

local function tick()
    local p = getPlayer()
    if not p then return end
    local t = getTimestampMs()
    if KnoxWalk.walking then
        local x = LEGS[KnoxWalk.leg]
        local busy = ISTimedActionQueue.isPlayerDoingAction(p)
        if busy and t - KnoxWalk.started < LEG_MAX_MS then return end
        KnoxWalk.walking = false
        local there = math.abs(p:getX() - (x + 0.5)) < 1.5
        if there then
            KnoxWalk.arrived = KnoxWalk.arrived + 1
            say(string.format("leg %d of %d arrived at x=%.1f,y=%.1f after %d ms", KnoxWalk.leg, #LEGS, p:getX(), p:getY(), t - KnoxWalk.started))
        else
            if busy then ISTimedActionQueue.clear(p) end
            say(string.format("leg %d of %d FAILED at x=%.1f,y=%.1f after %d ms (%s)", KnoxWalk.leg, #LEGS, p:getX(), p:getY(), t - KnoxWalk.started, busy and "still walking at the time limit" or "the walk ended short of the target"))
        end
        KnoxWalk.standUntil = t + STAND_MS
        return
    end
    if t < KnoxWalk.standUntil then return end
    if KnoxWalk.leg >= #LEGS then
        Events.OnTick.Remove(tick)
        say(string.format("done, %d of %d legs arrived", KnoxWalk.arrived, #LEGS))
        return
    end
    startLeg(p)
end

Events.OnTick.Add(tick)
say("walking across x = 7400 and back, " .. #LEGS .. " legs")
