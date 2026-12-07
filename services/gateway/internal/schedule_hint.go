package gateway

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/url"
	"strings"
	"time"

	schedulerv1 "agentenv/services/api/proto"
)

// buildScheduleHint inspects the incoming request and produces a structured
// scheduling hint. Requests that do not map to a known hint type return a nil
// hint. For cold-sandbox creation the request body is parsed to extract
// structured fields and then restored so the full body remains available for
// the upstream request.
// It only returns error when it's a fatal error and the request cannot be proceeded.
func buildScheduleHint(r *http.Request) (*schedulerv1.ScheduleRequestHint, error) {
	if r.Method != http.MethodPost {
		return nil, nil
	}
	switch strings.TrimRight(r.URL.Path, "/") {
	case "/sandboxes-cold":
		body, err := captureRequestBody(r)
		if err != nil {
			return nil, err
		}
		return &schedulerv1.ScheduleRequestHint{
			Kind: &schedulerv1.ScheduleRequestHint_NewColdSandbox{
				NewColdSandbox: parseNewColdSandboxHint(body),
			},
		}, nil
	case "/sandboxes", "/v2/sandboxes":
		body, err := captureRequestBody(r)
		if err != nil {
			return nil, err
		}
		return &schedulerv1.ScheduleRequestHint{
			Kind: &schedulerv1.ScheduleRequestHint_NewSandbox{
				NewSandbox: parseNewSandboxHint(body),
			},
		}, nil
	case "/templates/windows/import":
		body, err := captureRequestBody(r)
		if err != nil {
			return nil, err
		}
		var request struct {
			SourceTemplateID string `json:"sourceTemplateID"`
		}
		_ = json.Unmarshal(body, &request)
		return &schedulerv1.ScheduleRequestHint{
			Kind: &schedulerv1.ScheduleRequestHint_NewSandbox{
				NewSandbox: &schedulerv1.NewSandboxHint{
					TemplateId: request.SourceTemplateID,
					Runtime: &schedulerv1.RuntimeRequirement{
						Backend: "stratovirt", Architecture: "aarch64", VirtualizationMode: "kvm", NodeLocal: true,
					},
				},
			},
		}, nil
	default:
		return nil, nil
	}
}

// maxHintBodyBytes bounds how much of a request body the gateway buffers in
// memory while extracting a scheduling hint. Cold-sandbox creation bodies are
// small, so anything larger is assumed not worth inspecting. Keeping a bound
// here matters because hint extraction runs before upstream authentication;
// without it an unauthenticated client could force the gateway to buffer an
// arbitrarily large body.
const maxHintBodyBytes = 64 * 1024

// captureRequestBody buffers up to maxHintBodyBytes of the request body so a
// scheduling hint can be extracted, then restores r.Body so the full body
// remains available for the upstream request. If the body exceeds the budget,
// the buffered prefix is stitched back in front of the unread remainder (no
// full buffering) and a nil body is returned so the caller skips hint
// extraction.
func captureRequestBody(r *http.Request) ([]byte, error) {
	if r.Body == nil || r.Body == http.NoBody {
		return nil, nil
	}
	orig := r.Body
	buf, err := io.ReadAll(io.LimitReader(orig, maxHintBodyBytes+1))
	if err != nil {
		return nil, err
	}
	if int64(len(buf)) > maxHintBodyBytes {
		// Too large to inspect: restore the full stream without buffering the
		// remainder and skip hint extraction.
		r.Body = &prefixedBody{Reader: io.MultiReader(bytes.NewReader(buf), orig), closer: orig}
		return nil, nil
	}
	_ = orig.Close()
	r.Body = io.NopCloser(bytes.NewReader(buf))
	r.ContentLength = int64(len(buf))
	return buf, nil
}

// prefixedBody re-presents an already-partially-read body as a single
// ReadCloser: the buffered prefix followed by the unread remainder, while
// closing the underlying body.
type prefixedBody struct {
	io.Reader
	closer io.Closer
}

func (b *prefixedBody) Close() error { return b.closer.Close() }

// newColdSandboxBody mirrors the subset of NewColdSandbox
// (src/api/openapi.yml) that is relevant for scheduling.
type newColdSandboxBody struct {
	Image          string            `json:"image"`
	CPUCount       uint32            `json:"cpuCount"`
	MemoryMB       uint64            `json:"memoryMB"`
	Metadata       map[string]string `json:"metadata"`
	AttachedDrives []struct {
		Source struct {
			Image string `json:"image"`
		} `json:"source"`
	} `json:"attachedDrives"`
}

// parseNewColdSandboxHint extracts the structured cold-sandbox hint from the
// request body. Malformed or partial bodies yield a best-effort hint rather
// than an error, since scheduling hints are advisory.
func parseNewColdSandboxHint(body []byte) *schedulerv1.NewColdSandboxHint {
	hint := &schedulerv1.NewColdSandboxHint{}
	if len(body) == 0 {
		return hint
	}
	var parsed newColdSandboxBody
	if err := json.Unmarshal(body, &parsed); err != nil {
		return hint
	}
	hint.CpuCount = parsed.CPUCount
	hint.MemoryMb = parsed.MemoryMB
	hint.Metadata = parsed.Metadata
	if parsed.Image != "" {
		hint.Images = append(hint.Images, parsed.Image)
	}
	for _, drive := range parsed.AttachedDrives {
		if drive.Source.Image != "" {
			hint.Images = append(hint.Images, drive.Source.Image)
		}
	}
	return hint
}

// newSandboxBody mirrors the subset of NewSandbox (src/api/openapi.yml) that is
// relevant for scheduling.
type newSandboxBody struct {
	Metadata     map[string]string `json:"metadata"`
	TemplateID   string            `json:"templateID"`
	VolumeMounts []json.RawMessage `json:"volumeMounts"`
}

// parseNewSandboxHint extracts the structured sandbox hint from the request
// body. Malformed or partial bodies yield a best-effort hint rather than an
// error, since scheduling hints are advisory.
func parseNewSandboxHint(body []byte) *schedulerv1.NewSandboxHint {
	hint := &schedulerv1.NewSandboxHint{}
	if len(body) == 0 {
		return hint
	}
	var parsed newSandboxBody
	if err := json.Unmarshal(body, &parsed); err != nil {
		return hint
	}
	hint.Metadata = parsed.Metadata
	hint.TemplateId = parsed.TemplateID
	hint.AttachVolumes = len(parsed.VolumeMounts) != 0
	return hint
}

func (s *Server) resolveTemplateRuntime(ctx context.Context, hint *schedulerv1.NewSandboxHint) {
	if hint.GetTemplateId() == "" || hint.GetRuntime() != nil {
		return
	}
	ctx, cancel := context.WithTimeout(ctx, 2*time.Second)
	defer cancel()
	list, err := s.queryOnlyScheduler.ListNodes(ctx, &schedulerv1.ListNodesRequest{})
	if err != nil {
		return
	}
	nodes := list.GetNodes()
	results := make(chan *schedulerv1.RuntimeRequirement, len(nodes))
	for _, node := range nodes {
		go func() { results <- s.fetchTemplateRuntime(ctx, node, hint.GetTemplateId()) }()
	}
	for range nodes {
		select {
		case result := <-results:
			if result != nil {
				result.RequiresUblk = result.RequiresUblk || hint.GetAttachVolumes()
				hint.Runtime = result
				return
			}
		case <-ctx.Done():
			return
		}
	}
}

func (s *Server) fetchTemplateRuntime(ctx context.Context, node *schedulerv1.Node, templateID string) *schedulerv1.RuntimeRequirement {
	path := "/templates/" + templateID + "/requirements"
	escapedPath := "/templates/" + url.PathEscape(templateID) + "/requirements"
	endpoint, err := joinUpstream(node.GetEndpoint(), path, escapedPath, "")
	if err != nil {
		return nil
	}
	request, err := http.NewRequestWithContext(ctx, http.MethodGet, endpoint, nil)
	if err != nil {
		return nil
	}
	request.Header.Set(headerAPIKey, string(s.apiKey))
	// Node endpoints are discovered by the scheduler. Keep the API key on
	// those endpoints even if an upstream responds with a redirect.
	client := http.Client{
		Transport:     s.proxyTransport,
		CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse },
	}
	response, err := client.Do(request)
	if err != nil {
		return nil
	}
	defer response.Body.Close()
	if response.StatusCode != http.StatusOK {
		return nil
	}
	var payload struct {
		Backend            string `json:"backend"`
		Architecture       string `json:"architecture"`
		VirtualizationMode string `json:"virtualizationMode"`
		FirmwareDigest     string `json:"firmwareDigest"`
		VmmDigest          string `json:"vmmDigest"`
		CPUProfile         string `json:"cpuProfile"`
		NodeLocal          bool   `json:"nodeLocal"`
		RequiresUblk       bool   `json:"requiresUblk"`
	}
	if err := json.NewDecoder(io.LimitReader(response.Body, 8*1024)).Decode(&payload); err != nil || payload.Backend == "" {
		return nil
	}
	return &schedulerv1.RuntimeRequirement{
		Backend: payload.Backend, Architecture: payload.Architecture, VirtualizationMode: payload.VirtualizationMode,
		FirmwareDigest: payload.FirmwareDigest, VmmDigest: payload.VmmDigest, CpuProfile: payload.CPUProfile,
		NodeLocal: payload.NodeLocal, RequiresUblk: payload.RequiresUblk,
	}
}
