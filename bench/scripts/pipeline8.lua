init = function(args)
    local r = {}
    for i = 1, 8 do
        r[i] = wrk.format("GET", "/")
    end
    req = table.concat(r)
end

request = function()
    return req
end
