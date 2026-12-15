-- TEST ONLY (knox-frontdoor): the stock way of changing server, as the status quo beside the
-- door's border crossing. Run once, in the world on server A (joined at A's own port, no door),
-- by the test driver; it does nothing on its own.
--
-- It does what a player does, through the game's own calls:
--   1. leaves to the main menu: getCore():exitToMenu() (the disconnect dialog's own button);
--   2. on the main menu, opens the join dialog for B (ServerConnectPopup:setServer, as the game's
--      BootstrapConnectPopup does for +connect), fills in the account and presses Connect;
--   3. presses the new account's spawn, profession and character screens, as client.sh's join
--      file does (a stock server does not share characters, so B makes a new one).
--
-- The client's console.txt carries no clock (only a frame number), so every line ends with the
-- game's getTimestampMs() as " (t=<ms>)", and the reconnect is timed from that file alone:
--   knox-reconnect: leaving A for the main menu
--   knox-reconnect: on the main menu
--   knox-reconnect: pressed Connect to <ip>:<port> as <user>
--   knox-reconnect: in the world on B at x=<x>,y=<y>
-- The time a player loses is from the first line to the last.
--
-- Not known before the sitting: whether the game reloads its Lua on the way to the menu or into
-- B's world. If it does, the lines after that point are missing, and the run shows where the
-- driver must run the rest (the menu part again on the main menu, as PZ_LIVE_MENU_LUA does).
if KnoxReconnect then return end
local B_IP, B_PORT = "127.0.0.1", "27644"
local USER, PASS = "knoxac", "knox-reconnect-test"
KnoxReconnect = { pressed = false, ticks = 0, onMenu = false }

local function say(s) print("knox-reconnect: " .. s .. " (t=" .. tostring(getTimestampMs()) .. ")") end

local function menuStep()
    KnoxReconnect.ticks = KnoxReconnect.ticks + 1
    if KnoxReconnect.ticks % 30 ~= 0 then return end
    local ms = MainScreen and MainScreen.instance
    if not ms then return end
    if not KnoxReconnect.onMenu then
        KnoxReconnect.onMenu = true
        say("on the main menu")
    end
    local p = ServerConnectPopup and ServerConnectPopup.instance
    if not KnoxReconnect.pressed and p then
        if not p:isVisible() then
            p:setServer(B_IP, B_PORT, "")
            p:setVisible(true)
            return
        end
        if p.usernameEntry and p.connectBtn then
            KnoxReconnect.pressed = true
            p.usernameEntry:setText(USER)
            p.passwordEntry:setText(PASS)
            p:onOptionMouseDown(p.connectBtn)
            say("pressed Connect to " .. B_IP .. ":" .. B_PORT .. " as " .. USER)
        end
        return
    end
    if MapSpawnSelect and MapSpawnSelect.instance and MapSpawnSelect.instance:isVisible() then
        MapSpawnSelect.instance:clickNext()
    elseif ms.charCreationProfession and ms.charCreationProfession:isVisible() then
        ms.charCreationProfession:onOptionMouseDown(ms.charCreationProfession.playButton)
    elseif ms.charCreationMain and ms.charCreationMain:isVisible() then
        Events.OnFETick.Remove(menuStep)
        ms.charCreationMain:onOptionMouseDown(ms.charCreationMain.playButton)
    end
end

local function inWorld()
    local pl = getPlayer()
    if not pl or not KnoxReconnect.pressed then return end
    Events.OnTick.Remove(inWorld)
    say(string.format("in the world on B at x=%.1f,y=%.1f", pl:getX(), pl:getY()))
end

Events.OnFETick.Add(menuStep)
Events.OnTick.Add(inWorld)
say("leaving A for the main menu")
getCore():exitToMenu()
