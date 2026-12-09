/**
 * The to-do list. Every list and count is a live query: a change in this tab or in another tab
 * of the same site shows at once, and only the components whose result changed render again.
 */
import { type FormEvent, memo, useState } from "react";
import { type TodoDatabase, useCount, useDatabase, useQuery } from "./database.ts";

type Todo = NonNullable<Awaited<ReturnType<TodoDatabase["todos"]["get"]>>>;

export function App() {
  return (
    <main>
      <h1>To do</h1>
      <NewTodo />
      <TodoList />
      <Remaining />
    </main>
  );
}

function NewTodo() {
  const db = useDatabase();
  const [title, setTitle] = useState("");
  const add = async (event: FormEvent) => {
    event.preventDefault();
    if (!db || title.trim() === "") return;
    await db.todos.insert({ title: title.trim(), done: false });
    setTitle("");
  };
  return (
    <form onSubmit={add}>
      <input
        aria-label="New item"
        value={title}
        onChange={(event) => setTitle(event.target.value)}
        placeholder="What needs doing?"
      />
      <button type="submit" disabled={!db}>
        Add
      </button>
    </form>
  );
}

function TodoList() {
  // With no sort, records come by key; generated keys follow the time they were made.
  const todos = useQuery("todos");
  if (todos.status === "loading") return <p>Opening the database…</p>;
  if (todos.status === "error") return <p role="alert">{todos.error.message}</p>;
  if (todos.data.length === 0) return <p>Nothing to do.</p>;
  return (
    <ul>
      {todos.data.map((todo) => (
        <TodoItem key={todo.id} todo={todo} />
      ))}
    </ul>
  );
}

/** One item. `memo` skips it when the list changes elsewhere: the hook keeps its object. */
const TodoItem = memo(function TodoItem({ todo }: { todo: Todo }) {
  const db = useDatabase();
  return (
    <li>
      <label>
        <input
          type="checkbox"
          checked={todo.done}
          onChange={() => db?.todos.update(todo.id, { done: !todo.done })}
        />
        {todo.done ? <s>{todo.title}</s> : todo.title}
      </label>{" "}
      <button type="button" onClick={() => db?.todos.delete(todo.id)}>
        Delete
      </button>
    </li>
  );
});

function Remaining() {
  const open = useCount("todos", { where: { done: false } });
  if (open.status !== "ready") return null;
  return <p>{open.data === 1 ? "1 item left" : `${open.data} items left`}</p>;
}
