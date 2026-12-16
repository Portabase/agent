drop table if exists public.todos;
delete from auth.users where email = 'alice@example.com';

create table public.todos (
    id bigint generated always as identity primary key,
    title text not null,
    owner uuid references auth.users (id)
);

insert into auth.users (instance_id, id, aud, role, email)
values ('00000000-0000-0000-0000-000000000000', gen_random_uuid(), 'authenticated', 'authenticated', 'alice@example.com');

insert into public.todos (title, owner)
select title, (select id from auth.users where email = 'alice@example.com')
from unnest(array['one', 'two', 'three']) as title;

do $$
begin
    if not exists (select from pg_roles where rolname = 'app_reader') then
        create role app_reader login password 'readerpw';
    end if;
end
$$;

grant select on public.todos to app_reader;
alter table public.todos enable row level security;
create policy owner_reads on public.todos for select using (auth.uid() = owner);
