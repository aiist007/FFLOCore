-- wrk script for benchmarking FFLOCore streaming (SSE) endpoint

local body = '{"model":"bench","messages":[{"role":"user","content":"Hello, benchmark!"}],"stream":true,"max_tokens":200}'

request = function()
   wrk.headers["Content-Type"] = "application/json"
   wrk.headers["Authorization"] = "Bearer bench-key"
   return wrk.format("POST", nil, nil, body)
end
