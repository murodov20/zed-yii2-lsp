<?php

namespace app\models;

class Post
{
    /** @var string */
    public $title = '';

    public function url(): string
    {
        return '/post';
    }
}
