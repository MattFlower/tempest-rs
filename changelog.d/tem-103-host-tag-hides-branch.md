### Fixed

- On an SSH host whose clone has a tag with the same name as a branch, Tempest now sees that the branch's name is taken. Before, ticket pickup there could choose that name, have Git refuse it, and choose it again on every later attempt; a fan-out on that host could plan a name that was already taken.
