-- wrk script for benchmarking FFLOCore chat completions endpoint
-- Sends non-streaming OpenAI Chat Completion requests

local body = '{"model":"bench","messages":[{"role":"user","content":"Hello, benchmark!"}],"stream":false,"max_tokens":200}'

request = function()
   wrk.headers["Content-Type"] = "application/json"
   wrk.headers["Authorization"] = "Bearer bench-key"
   return wrk.format("POST", nil, nil, body)
end
