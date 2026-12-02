package notifiers

import (
	"context"

	"github.com/gofrs/uuid/v5"

	"github.com/reynn/notifier/internal/types"
)

type (
	// Sender represents a notification sender.
	Sender interface {
		Send(context.Context, *types.Notification) (uuid.UUID, error)
	}
)
