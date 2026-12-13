-- Bootstrap content for the default app.
--
-- This is a seed, not configuration: endpoint ids below must exist in the
-- deployment config, and readiness fails before intake if they do not.
-- Functional changes should go through the admin API so validation and
-- versioning apply.

INSERT INTO templates
  (id, app_id, name, version, subject, default_body, channel_bodies, is_current)
VALUES
  ('00000000-0000-7000-8000-000000000001', 'default', 'build_failed', 1,
   'Build failed: {{ data.repo }}',
   'Build {{ data.repo }} failed. {{ data.run_url }}',
   '{"discord":"**Build failed:** {{ data.repo }}","sms":"Build failed: {{ data.repo }}"}'::jsonb,
   true);

INSERT INTO routing_rules
  (id, app_id, event, rule_set_version, priority, match, actions, enabled)
VALUES
  ('00000000-0000-7000-8000-000000000010', 'default', 'build_failed', 1, 10,
   '{"recipient":{"attributes":{"tier":"oncall"}}}'::jsonb,
   '[{"channel":"discord","endpoint":"ops-alerts"},{"channel":"webhook","endpoint":"crm-sync"},{"channel":"email","endpoint":"smtp-default","to":"recipient.email"},{"channel":"sms","endpoint":"twilio-default","to":"recipient.phone"}]'::jsonb,
   true),
  ('00000000-0000-7000-8000-000000000011', 'default', 'build_failed', 1, 100,
   '{}'::jsonb,
   '[{"channel":"discord","endpoint":"ops-alerts"},{"channel":"webhook","endpoint":"crm-sync"}]'::jsonb,
   true);
