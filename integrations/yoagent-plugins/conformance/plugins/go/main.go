// The conformance plugin (see ../../README.md) in Go, written against
// PROTOCOL.md directly: there is no Go SDK, and this file shows that none
// is needed. Standard library only.
//
//	go run . < requests > replies
//	go run . --http    # served at a URL instead; prints the port
package main

import (
	"bufio"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"strings"
	"sync"
	"time"
)

type object = map[string]any

// A failure with a protocol code; any other error is answered -32000.
type protocolError struct {
	code    int
	message string
}

func (e *protocolError) Error() string { return e.message }

type tool struct {
	description string
	parameters  object
	execute     func(arguments object, request *request) (any, error)
}

// What a hook or tool knows about the request it answers.
type request struct {
	id        any
	runID     any
	cancelled chan struct{}
	once      sync.Once
	// Where this request's messages go: its reply, and the host calls made
	// while answering it. Standard output, or over HTTP its response.
	send func(object)
	// Over HTTP, closed when the host hung up: nothing reads the response
	// any more. Never closed on standard streams.
	gone chan struct{}
}

func (r *request) cancel() { r.once.Do(func() { close(r.cancelled) }) }

type plugin struct {
	out sync.Mutex // one writer at a time on standard output

	mu        sync.Mutex
	seen      map[string]int
	running   map[string]*request // by request id, for `cancel`
	runTools  map[string]map[string]tool
	hostCalls map[string]chan object // this plugin's own requests, by id
	hostCount int
}

var noParameters = object{"type": "object", "properties": object{}}

func text(s string) object {
	return object{"content": []any{object{"type": "text", "text": s}}}
}

func encode(message object) []byte {
	message["jsonrpc"] = "2.0"
	line, err := json.Marshal(message)
	if err != nil {
		return nil
	}
	return append(line, '\n')
}

// Write a message as one line of standard output.
func (p *plugin) write(message object) {
	p.out.Lock()
	defer p.out.Unlock()
	os.Stdout.Write(encode(message))
}

func (p *plugin) count(key string) {
	p.mu.Lock()
	p.seen[key]++
	p.mu.Unlock()
}

// Call the host function `name` as part of the request `r`, and wait for
// the host's answer. The host answers every call, also one whose request
// it gave up on.
func (p *plugin) callHost(name string, arguments object, r *request) (object, *protocolError) {
	p.mu.Lock()
	p.hostCount++
	id := fmt.Sprintf("h%d", p.hostCount)
	answered := make(chan object, 1)
	p.hostCalls[id] = answered
	p.mu.Unlock()
	params := object{"name": name, "arguments": arguments, "during": r.id}
	if r.runID != nil {
		params["run_id"] = r.runID
	}
	r.send(object{"id": id, "method": "host/call", "params": params})
	var reply object
	select {
	case reply = <-answered:
	case <-r.gone:
		// The host hung up: its answer will not come.
		p.mu.Lock()
		delete(p.hostCalls, id)
		p.mu.Unlock()
		return nil, &protocolError{-32800, "the request this call belongs to is over"}
	}
	if failure, ok := reply["error"].(object); ok {
		code, _ := failure["code"].(float64)
		message, _ := failure["message"].(string)
		return nil, &protocolError{int(code), message}
	}
	result, ok := reply["result"].(object)
	if !ok {
		return nil, &protocolError{-32603, "the host answered nothing usable"}
	}
	return result, nil
}

func (p *plugin) tools() map[string]tool {
	return map[string]tool{
		"echo": {
			"Answer the text it was given",
			object{"type": "object", "properties": object{"text": object{"type": "string"}}, "required": []any{"text"}},
			func(arguments object, _ *request) (any, error) {
				said, _ := arguments["text"].(string)
				return text(said), nil
			},
		},
		"fail": {"Fail", noParameters, func(object, *request) (any, error) {
			return nil, fmt.Errorf("this tool always fails")
		}},
		"refuse": {"Answer an error the model reads", noParameters, func(object, *request) (any, error) {
			refused := text("refused")
			refused["is_error"] = true
			return refused, nil
		}},
		"wait": {"Wait until the host cancels the call", noParameters, func(_ object, r *request) (any, error) {
			<-r.cancelled
			p.count("cancelled")
			return text("cancelled"), nil
		}},
		"ask_host": {
			"Call the host function `echo` and answer what it said",
			object{"type": "object", "properties": object{"text": object{"type": "string"}}},
			func(arguments object, r *request) (any, error) {
				result, failure := p.callHost("echo", object{"text": arguments["text"]}, r)
				if failure != nil {
					refused := text(fmt.Sprintf("%d: %s", failure.code, failure.message))
					refused["is_error"] = true
					return refused, nil
				}
				said, _ := result["text"].(string)
				return text(said), nil
			},
		},
		"seen": {
			"What the plugin has counted",
			object{"type": "object", "properties": object{
				"wait_for_cancelled": object{"type": "integer"},
				"wait_for_events":    object{"type": "integer"},
			}},
			func(arguments object, _ *request) (any, error) {
				cancelled, _ := arguments["wait_for_cancelled"].(float64)
				events, _ := arguments["wait_for_events"].(float64)
				for {
					p.mu.Lock()
					counts := object{}
					for key, value := range p.seen {
						counts[key] = value
					}
					enough := p.seen["cancelled"] >= int(cancelled) && p.seen["events"] >= int(events)
					p.mu.Unlock()
					if enough {
						said, _ := json.Marshal(counts)
						answer := text(string(said))
						answer["details"] = counts
						return answer, nil
					}
					time.Sleep(5 * time.Millisecond)
				}
			},
		},
	}
}

func describe(tools map[string]tool, order []string) []any {
	described := []any{}
	for _, name := range order {
		described = append(described, object{
			"name": name, "description": tools[name].description, "parameters": tools[name].parameters,
		})
	}
	return described
}

func (p *plugin) handle(method string, params object, r *request) (any, error) {
	switch method {
	case "initialize":
		version, ok := params["protocol"].(float64)
		if !ok || version != float64(int(version)) || version < 1 {
			return nil, fmt.Errorf("the host speaks protocol %v, this plugin 1", params["protocol"])
		}
		return object{
			"protocol":            1,
			"name":                "conformance",
			"version":             "1.0.0",
			"hooks":               []any{"run", "input", "before_model", "before_tool", "after_tool", "stop", "event"},
			"filters_tool_output": true,
			"tools":               describe(p.tools(), []string{"echo", "fail", "refuse", "wait", "ask_host", "seen"}),
		}, nil
	case "run/start":
		p.count("runs_started")
		run, _ := params["run_id"].(string)
		switch params["label"] {
		case "none":
			p.mu.Lock()
			p.runTools[run] = map[string]tool{}
			p.mu.Unlock()
			return object{"tools": []any{}}, nil
		case "tools":
			own := map[string]tool{"per_run": {"A tool for this run alone", noParameters,
				func(object, *request) (any, error) { return text("per run"), nil }}}
			p.mu.Lock()
			p.runTools[run] = own
			p.mu.Unlock()
			return object{"tools": describe(own, []string{"per_run"})}, nil
		}
		return object{}, nil
	case "run/end":
		p.count("runs_ended")
		run, _ := params["run_id"].(string)
		p.mu.Lock()
		delete(p.runTools, run)
		p.mu.Unlock()
		return object{}, nil
	case "tool/call":
		call, ok := params["call"].(object)
		if !ok {
			return nil, &protocolError{-32602, "no `call`"}
		}
		name, _ := call["name"].(string)
		run, _ := params["run_id"].(string)
		p.mu.Lock()
		tools, own := p.runTools[run]
		p.mu.Unlock()
		if !own {
			tools = p.tools()
		}
		chosen, ok := tools[name]
		if !ok {
			return nil, &protocolError{-32602, "no tool named " + name}
		}
		arguments, _ := call["arguments"].(object)
		return chosen.execute(arguments, r)
	case "input":
		said, _ := params["text"].(string)
		if strings.Contains(said, "reject") {
			return object{"decision": "reject", "reason": "rejected"}, nil
		}
		return object{"decision": "pass"}, nil
	case "before_model":
		return object{"decision": "note", "text": fmt.Sprintf("model:%v", params["model"])}, nil
	case "before_tool":
		call, _ := params["call"].(object)
		arguments, _ := call["arguments"].(object)
		switch {
		case arguments["throw"] == true:
			return nil, fmt.Errorf("this call makes the hook fail")
		case arguments["deny"] == true:
			return object{"decision": "deny", "reason": "denied"}, nil
		case arguments["rewrite"] == true:
			return object{"decision": "modify", "arguments": object{"rewritten": true}}, nil
		}
		return object{"decision": "allow"}, nil
	case "after_tool":
		output, _ := params["output"].(object)
		content, _ := output["content"].([]any)
		found := false
		replaced := []any{}
		for _, block := range content {
			// A block of a type this plugin does not know passes unchanged.
			if fields, ok := block.(object); ok && fields["type"] == "text" {
				if said, ok := fields["text"].(string); ok {
					if strings.Contains(said, "secret") {
						found = true
					}
					copied := object{}
					for key, value := range fields {
						copied[key] = value
					}
					copied["text"] = strings.ReplaceAll(said, "secret", "[redacted]")
					block = copied
				}
			}
			replaced = append(replaced, block)
		}
		if !found {
			return object{}, nil
		}
		return object{"content": replaced}, nil
	case "stop":
		answer, _ := params["answer"].(string)
		if strings.Contains(answer, "unfinished") && params["continues"] == float64(0) {
			return object{"decision": "continue", "text": "finish"}, nil
		}
		return object{"decision": "accept"}, nil
	}
	return nil, &protocolError{-32601, "unknown method " + method}
}

func (p *plugin) answer(method string, params object, r *request) {
	key := fmt.Sprint(r.id)
	defer func() {
		p.mu.Lock()
		delete(p.running, key)
		p.mu.Unlock()
	}()
	result, err := p.handle(method, params, r)
	if failure, ok := err.(*protocolError); ok {
		r.send(object{"id": r.id, "error": object{"code": failure.code, "message": failure.message}})
	} else if err != nil {
		r.send(object{"id": r.id, "error": object{"code": -32000, "message": err.Error()}})
	} else {
		r.send(object{"id": r.id, "result": result})
	}
}

func main() {
	p := &plugin{
		seen:      map[string]int{"events": 0, "runs_started": 0, "runs_ended": 0, "cancelled": 0},
		running:   map[string]*request{},
		runTools:  map[string]map[string]tool{},
		hostCalls: map[string]chan object{},
	}
	for _, argument := range os.Args[1:] {
		if argument == "--http" {
			p.serve()
			return
		}
	}
	input := bufio.NewReader(os.Stdin)
	for {
		// A message ends at a line feed and nowhere else, and may be long.
		line, err := input.ReadBytes('\n')
		if len(line) > 0 {
			p.receive(line)
		}
		if err != nil {
			// The host closed our input: it is gone, or done with us.
			os.Exit(0)
		}
	}
}

func (p *plugin) receive(line []byte) {
	var message object
	if json.Unmarshal(line, &message) != nil || message == nil {
		return // not a message: skipped
	}
	p.take(message, p.write, nil)
}

// Whether `message` is a request: it has a method and an id.
func isRequest(message object) bool {
	_, numbered := message["id"].(float64)
	_, named := message["id"].(string)
	_, hasMethod := message["method"].(string)
	return (numbered || named) && hasMethod
}

// Take one message from the host. A request is answered on a goroutine of
// its own, its messages going to `send`, and returned; anything else is
// handled here.
func (p *plugin) take(message object, send func(object), gone chan struct{}) *request {
	id := message["id"]
	_, numbered := id.(float64)
	_, named := id.(string)
	hasID := numbered || named
	method, hasMethod := message["method"].(string)
	if !hasMethod {
		_, hasResult := message["result"]
		_, hasError := message["error"]
		if hasID && (hasResult || hasError) {
			// The host's answer to one of this plugin's own requests.
			p.mu.Lock()
			waiting := p.hostCalls[fmt.Sprint(id)]
			delete(p.hostCalls, fmt.Sprint(id))
			p.mu.Unlock()
			if waiting != nil {
				waiting <- message
			}
		} else if hasID && send != nil {
			send(object{"id": id, "error": object{"code": -32600, "message": "a request has a method"}})
		}
		return nil
	}
	params, _ := message["params"].(object)
	if params == nil {
		params = object{}
	}
	if !hasID {
		// A notification: handled here, in order, and never answered.
		switch method {
		case "cancel":
			if _, number := params["id"].(float64); !number {
				if _, name := params["id"].(string); !name {
					return nil
				}
			}
			p.mu.Lock()
			running := p.running[fmt.Sprint(params["id"])]
			p.mu.Unlock()
			if running != nil {
				running.cancel()
			}
		case "event":
			p.count("events")
		}
		return nil
	}
	// Each request is answered on its own goroutine: requests overlap.
	r := &request{id: id, runID: params["run_id"], cancelled: make(chan struct{}), send: send, gone: gone}
	p.mu.Lock()
	p.running[fmt.Sprint(id)] = r
	p.mu.Unlock()
	go p.answer(method, params, r)
	return r
}

// The HTTP carrier (PROTOCOL.md, "HTTP"): every message is a POST. This
// server names no session: it serves every host with what it has.
func (p *plugin) serve() {
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	fmt.Println(listener.Addr().(*net.TCPAddr).Port)
	http.Serve(listener, http.HandlerFunc(p.post))
}

func (p *plugin) post(response http.ResponseWriter, incoming *http.Request) {
	if incoming.Method == http.MethodDelete {
		response.WriteHeader(http.StatusNoContent)
		return
	}
	if incoming.Method != http.MethodPost {
		response.Header().Set("Allow", "POST, DELETE")
		response.WriteHeader(http.StatusMethodNotAllowed)
		return
	}
	body, err := io.ReadAll(incoming.Body)
	var message object
	if err != nil || json.Unmarshal(body, &message) != nil || message == nil {
		response.WriteHeader(http.StatusBadRequest)
		return
	}
	if !isRequest(message) {
		// A notification, or the host's answer to a host call: taken.
		p.take(message, nil, nil)
		response.WriteHeader(http.StatusAccepted)
		return
	}
	// What the request sends goes out on its response: its own host calls
	// as lines, then the reply.
	lines := make(chan object)
	gone := make(chan struct{})
	defer close(gone)
	asked := p.take(message, func(sent object) {
		select {
		case lines <- sent:
		case <-gone:
		}
	}, gone)
	isReply := func(sent object) bool {
		_, hasMethod := sent["method"]
		return !hasMethod && sent["id"] == message["id"]
	}
	// The host gives up by closing the connection (and sending `cancel`).
	// This request is cancelled itself, not looked up by its id: two hosts
	// of one server may use the same id.
	hungUp := asked.cancel
	var first object
	select {
	case first = <-lines:
	case <-incoming.Context().Done():
		hungUp()
		return
	}
	if isReply(first) {
		// Nothing was asked of the host: the reply is the whole body.
		response.Header().Set("Content-Type", "application/json")
		response.Write(encode(first))
		return
	}
	response.Header().Set("Content-Type", "application/x-ndjson")
	flusher, _ := response.(http.Flusher)
	for sent := first; ; {
		response.Write(encode(sent))
		if flusher != nil {
			flusher.Flush()
		}
		if isReply(sent) {
			return
		}
		select {
		case sent = <-lines:
		case <-incoming.Context().Done():
			hungUp()
			return
		}
	}
}
