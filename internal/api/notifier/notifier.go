package notifier

import (
	"context"
	"fmt"
	"net/http"

	"connectrpc.com/connect"
	"connectrpc.com/otelconnect"
	"github.com/gofrs/uuid/v5"

	v1 "github.com/reynn/notifier/gen/proto/notifier/v1"
	"github.com/reynn/notifier/gen/proto/notifier/v1/notifierv1connect"
	"github.com/reynn/notifier/internal/notifiers"
	"github.com/reynn/notifier/internal/types"
)

type (
	storeWriter interface {
		SaveNotification(ctx context.Context, notif *types.Notification) error
	}
	storeReader interface {
		NotificationByID(ctx context.Context, id uuid.UUID) (*types.Notification, error)
	}
	storeReaderWriter interface {
		storeReader
		storeWriter
	}
	Service struct {
		store storeReaderWriter
	}
	Config struct {
		Store     storeReaderWriter
		Notifiers map[types.NotificationType]notifiers.Sender
	}
)

func NewService(c Config) *Service {
	return &Service{
		store: c.Store,
	}
}

func (s *Service) Register(mux *http.ServeMux) {
	oc, _ := otelconnect.NewInterceptor()
	mux.Handle(notifierv1connect.NewNotificationServiceHandler(
		s, connect.WithInterceptors(oc),
	))
}

var unimplementedErr = connect.NewError(connect.CodeUnimplemented, fmt.Errorf(""))

func (s *Service) SendNotification(ctx context.Context, req *connect.Request[v1.SendNotificationRequest]) (*connect.Response[v1.SendNotificationResponse], error) {
	return nil, unimplementedErr
}

func (s *Service) GetNotification(ctx context.Context, req *connect.Request[v1.GetNotificationRequest]) (*connect.Response[v1.GetNotificationResponse], error) {
	return nil, unimplementedErr
}

func (s *Service) DeleteNotification(context.Context, *connect.Request[v1.DeleteNotificationRequest]) (*connect.Response[v1.DeleteNotificationResponse], error) {
	return nil, unimplementedErr
}

func NotificationPriorityToProto(p types.NotificationPriority) v1.NotificationPriority {
	switch p {
	case types.NotificationPriorityHigh:
		return v1.NotificationPriority_HIGH
	case types.NotificationPriorityLow:
		return v1.NotificationPriority_LOW
	default:
		return v1.NotificationPriority_DEFAULT
	}
}

func NotificationStatusToProto(s types.NotificationStatus) v1.NotificationStatus {
	switch s {
	case types.NotificationStatusCompleted:
		return v1.NotificationStatus_COMPLETED
	case types.NotificationStatusFailed:
		return v1.NotificationStatus_FAILED
	default:
		return v1.NotificationStatus_SUBMITTED
	}
}
